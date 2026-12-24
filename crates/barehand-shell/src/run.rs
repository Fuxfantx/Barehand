//! Run one script in the chosen interpreter, with a Job Object for the process tree and a merged
//! stdout/stderr pipe.

use std::collections::BTreeMap;
use std::ffi::{OsString, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use barehand_core::CancelToken;
use barehand_core::config::ShellEnvironmentPolicy;
use barehand_core::script::ShellInstance;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HANDLE_FLAGS, INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::ReadFile;
use windows::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject};
use windows::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::PCWSTR;

use crate::{ShellError, ShellResult};

/// What one shell invocation needs.
pub struct RunRequest<'a> {
    /// Interpreter family and executable.
    pub engine: &'a ShellInstance,
    /// Script text in that interpreter's language.
    pub command: &'a str,
    /// Working directory.
    pub cwd: &'a Path,
    /// Cooperative stop.
    pub cancel: &'a CancelToken,
    /// Session id exported as `BAREHAND_SESSION`.
    pub session_id: Option<&'a str>,
    /// Extra environment overrides.
    pub extra_env: &'a [(String, String)],
    /// Environment filter for the child process, when configured.
    pub env_policy: Option<&'a ShellEnvironmentPolicy>,
}

fn wide_z(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Standard Windows command-line quoting.
fn quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".into();
    }
    if !arg.chars().any(|c| matches!(c, ' ' | '\t' | '"' | '\n' | '\r')) {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..=backslashes * 2 {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            other => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(other);
            }
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

fn join_args(args: &[String]) -> String {
    args.iter().map(|arg| quote_arg(arg)).collect::<Vec<_>>().join(" ")
}

struct TempScript {
    path: PathBuf,
}

impl Drop for TempScript {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The startup script that installs the terminal's prompt/alias hooks.
///
/// It is handed to the shell as a startup file, never typed into the terminal: typing it made the
/// line editor echo the whole setup in colour at the first message of a conversation, and the
/// following clear made that look like a bug. The file lives until its shell session is dropped.
pub struct TerminalSetup {
    path: PathBuf,
}

impl TerminalSetup {
    /// The file the interpreter should be pointed at.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TerminalSetup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Write [`terminal_setup`] to a temporary startup file for a real shell.
pub fn terminal_setup_file(setup: &str) -> Result<TerminalSetup, ShellError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join("barehand-shell");
    std::fs::create_dir_all(&dir).map_err(|error| ShellError::Io {
        path: dir.clone(),
        message: error.to_string(),
    })?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = dir.join(format!(
        "bh_terminal_{}_{}_{}.ps1",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        nonce
    ));
    let mut bytes = Vec::new();
    // Windows PowerShell 5.1 needs a BOM to read a UTF-8 script; PowerShell 7 accepts it.
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(setup.as_bytes());
    std::fs::write(&path, bytes).map_err(|error| ShellError::Io {
        path: path.clone(),
        message: error.to_string(),
    })?;
    Ok(TerminalSetup { path })
}

/// Arguments that launch the interactive shell with `setup` as a startup file instead of echoing
/// setup commands. The reference profiles are loaded by the startup file itself.
pub fn terminal_args(setup: &Path) -> Vec<String> {
    vec![
        "-NoLogo".to_owned(),
        "-NoProfile".to_owned(),
        "-NoExit".to_owned(),
        "-ExecutionPolicy".to_owned(),
        "Bypass".to_owned(),
        "-File".to_owned(),
        setup.to_string_lossy().into_owned(),
    ]
}

fn powershell_alias(barehand: Option<&Path>) -> String {
    // Windows PowerShell 5.1 does not hand a GUI-subsystem executable's stdout to its pipeline,
    // so the function starts the exact executable with redirected handles. The path is a literal
    // inside the injected function; the executable's name and any environment variable do not
    // matter.
    barehand
        .map(|path| {
            let quoted = path.to_string_lossy().replace('\'', "''");
            format!(
                "function global:barehand {{\r\n\
  $o = [System.IO.Path]::GetTempFileName()\r\n\
  $e = [System.IO.Path]::GetTempFileName()\r\n\
  try {{\r\n\
    $p = Start-Process -FilePath '{quoted}' -ArgumentList @($args) -NoNewWindow -Wait -PassThru -RedirectStandardOutput $o -RedirectStandardError $e\r\n\
    if (Test-Path -LiteralPath $o) {{ Get-Content -Raw -LiteralPath $o }}\r\n\
    if (Test-Path -LiteralPath $e) {{ [Console]::Error.Write([System.IO.File]::ReadAllText($e)) }}\r\n\
    $global:LASTEXITCODE = $p.ExitCode\r\n\
  }} finally {{\r\n\
    Remove-Item -LiteralPath $o,$e -Force -ErrorAction SilentlyContinue\r\n\
  }}\r\n\
}}\r\n"
            )
        })
        .unwrap_or_default()
}

fn powershell_script(command: &str, barehand: Option<&Path>) -> String {
    let function = powershell_alias(barehand);
    format!(
        "$ErrorActionPreference = 'Continue'\r\n\
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)\r\n\
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)\r\n\
$global:LASTEXITCODE = 0\r\n\
{function}\
{command}\r\n\
$__barehand_ok = $?\r\n\
if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }}\r\n\
if (-not $__barehand_ok) {{ exit 1 }}\r\n\
exit 0\r\n"
    )
}

/// Startup commands for the interactive terminal that the shell tool shares with the person.
///
/// The alias reaches `barehand` without an environment variable. The prompt prints a private OSC
/// marker carrying the last exit code and whether the setup has armed it. The shell tool drops the
/// setup's output and waits for the first armed marker before sending a command, so the marker can
/// never be mistaken for a command that has not run yet. `clear` hides the setup echo.
#[must_use]
pub fn terminal_setup(barehand: Option<&Path>, nonce: &str) -> String {
    let alias = powershell_alias(barehand);
    format!(
        "$__barehand_profiles = @($PROFILE.AllUsersAllHosts, $PROFILE.AllUsersCurrentHost, $PROFILE.CurrentUserAllHosts, $PROFILE.CurrentUserCurrentHost)\n\
foreach ($__barehand_profile in $__barehand_profiles) {{\n\
  if ($__barehand_profile -and (Test-Path -LiteralPath $__barehand_profile -PathType Leaf)) {{ . $__barehand_profile }}\n\
}}\n\
{alias}\
$env:GIT_PAGER = 'cat'; $env:PAGER = 'cat'; $env:SYSTEMD_PAGER = 'cat'\n\
$global:__barehand_prompt = $function:prompt\n\
$global:__barehand_ready_armed = $false\n\
function global:prompt {{\n\
  $__barehand_ok = $?\n\
  $__barehand_code = $LASTEXITCODE\n\
  [Console]::Out.Write(\"$([char]27)]1337;barehand={nonce};$__barehand_code;$([int]$__barehand_ok);$([int]$global:__barehand_ready_armed)$([char]7)\")\n\
  if ($global:__barehand_prompt) {{ & $global:__barehand_prompt }} else {{ \"PS $($executionContext.SessionState.Path.CurrentLocation)> \" }}\n\
}}\n\
Clear-Host; [Console]::Write(\"$([char]27)[3J\"); $global:__barehand_ready_armed = $true\n"
    )
}

fn create_script(command: &str, barehand: Option<&Path>) -> Result<(TempScript, Vec<String>), ShellError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join("barehand-shell");
    std::fs::create_dir_all(&dir).map_err(|error| ShellError::Io {
        path: dir.clone(),
        message: error.to_string(),
    })?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = dir.join(format!(
        "bh_{}_{}_{}.ps1",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        nonce
    ));
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(powershell_script(command, barehand).as_bytes());
    std::fs::write(&path, bytes).map_err(|error| ShellError::Io {
        path: path.clone(),
        message: error.to_string(),
    })?;
    let script = TempScript { path: path.clone() };
    let script_text = path.to_string_lossy().into_owned();
    let args = vec![
        "-NoLogo".into(),
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-ExecutionPolicy".into(),
        "Bypass".into(),
        "-File".into(),
        script_text,
    ];
    Ok((script, args))
}

struct OwnedHandle(Option<HANDLE>);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Self {
        Self(Some(handle))
    }
    fn get(&self) -> HANDLE {
        self.0.unwrap_or(INVALID_HANDLE_VALUE)
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take()
            && !handle.is_invalid()
        {
            // SAFETY: the owned handle is not used again.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

// Only the two standard-I/O handles may enter the child. Inheriting all live inheritable
// handles races concurrent shell calls and lets an unrelated command keep another pipe open.
struct HandleList {
    storage: Vec<usize>,
}

impl HandleList {
    fn new(handles: &[HANDLE]) -> windows::core::Result<Self> {
        let mut bytes = 0;
        // SAFETY: the first call queries the required allocation size (and intentionally fails).
        unsafe {
            let _ = InitializeProcThreadAttributeList(None, 1, None, &mut bytes);
        }
        let mut storage = vec![0usize; bytes.div_ceil(std::mem::size_of::<usize>())];
        let pointer = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
        // SAFETY: storage is aligned and large enough; only initialized lists are wrapped.
        unsafe {
            InitializeProcThreadAttributeList(Some(pointer), 1, None, &mut bytes)?;
        }
        let mut list = Self { storage };
        // SAFETY: handles is a live array for this call and remains live until CreateProcessW.
        unsafe {
            UpdateProcThreadAttribute(
                list.get(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast()),
                std::mem::size_of_val(handles),
                None,
                None,
            )?;
        }
        Ok(list)
    }

    fn get(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.storage.as_mut_ptr().cast())
    }
}

impl Drop for HandleList {
    fn drop(&mut self) {
        // SAFETY: this list was initialized and its storage is still alive.
        unsafe {
            DeleteProcThreadAttributeList(self.get());
        }
    }
}

fn env_block(policy: Option<&ShellEnvironmentPolicy>, overrides: &[(String, String)]) -> Vec<u16> {
    env_block_from(std::env::vars_os(), policy, overrides)
}

fn env_block_from<I>(base: I, policy: Option<&ShellEnvironmentPolicy>, overrides: &[(String, String)]) -> Vec<u16>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut entries: BTreeMap<String, (OsString, OsString)> = BTreeMap::new();
    for (key, value) in base {
        if key.is_empty() {
            continue;
        }
        let key_text = key.to_string_lossy();
        if key_text.contains('=') || key_text.contains('\0') {
            continue;
        }
        if policy.is_some_and(|policy| !policy.keeps(&key_text)) {
            continue;
        }
        entries.insert(key_text.to_uppercase(), (key, value));
    }
    if let Some(policy) = policy {
        for (key, value) in &policy.set {
            if key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0') {
                continue;
            }
            entries.insert(key.to_uppercase(), (OsString::from(key), OsString::from(value)));
        }
    }
    for (key, value) in overrides {
        if key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0') {
            continue;
        }
        entries.insert(key.to_uppercase(), (OsString::from(key), OsString::from(value)));
    }
    let mut block = Vec::new();
    for (_, (key, value)) in entries {
        block.extend(key.encode_wide());
        block.push(b'=' as u16);
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

// Poll before reading: descendants may retain the pipe after the interpreter exits.
// This removes the blocking reader thread, per-chunk allocation and bounded queue.
pub(super) fn drain_available(
    handle: HANDLE,
    buffer: &mut [u8],
    on_chunk: &mut dyn FnMut(&[u8]),
    output_bytes: &mut u64,
) -> (bool, bool) {
    let mut consumed = false;
    // Bound each batch so a continuous producer cannot starve cancellation or deadlines.
    for _ in 0..16 {
        let mut available = 0;
        // SAFETY: handle is our live pipe read end; available is a valid out-parameter.
        if unsafe { PeekNamedPipe(handle, None, 0, None, Some(&mut available), None) }.is_err() {
            return (false, consumed);
        }
        if available == 0 {
            break;
        }
        let count = (available as usize).min(buffer.len());
        let mut read = 0;
        // SAFETY: this is the only reader; the peek reported at least count available bytes,
        // so this read cannot block waiting for a writer, even if a descendant retains the pipe.
        if unsafe { ReadFile(handle, Some(&mut buffer[..count]), Some(&mut read), None) }.is_err() || read == 0 {
            return (false, consumed);
        }
        *output_bytes = output_bytes.saturating_add(u64::from(read));
        on_chunk(&buffer[..read as usize]);
        consumed = true;
    }
    (true, consumed)
}

/// Execute one script. A stop terminates the whole Job Object.
pub fn run(request: &RunRequest<'_>, on_chunk: &mut dyn FnMut(&[u8])) -> Result<ShellResult, ShellError> {
    if request.cancel.is_cancelled() {
        return Err(ShellError::Cancelled);
    }
    let engine = request.engine;
    if !engine.path.is_file() {
        return Err(ShellError::Spawn {
            path: engine.path.clone(),
            message: "the interpreter executable does not exist".into(),
        });
    }
    if let Err(error) = std::fs::create_dir_all(request.cwd) {
        return Err(ShellError::Io {
            path: request.cwd.to_path_buf(),
            message: error.to_string(),
        });
    }
    let barehand = std::env::current_exe().ok();
    let (script, args) = create_script(request.command, barehand.as_deref())?;
    let _script = &script;

    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(engine.path.to_string_lossy().into_owned());
    argv.extend(args);
    let command_line_text = join_args(&argv);
    let mut command_line = wide_z(&command_line_text);
    let application = wide_z(&engine.path.to_string_lossy());
    let cwd = wide_z(&request.cwd.to_string_lossy());

    let mut overrides: Vec<(String, String)> = Vec::new();
    if let Some(session) = request.session_id {
        overrides.push(("BAREHAND_SESSION".into(), session.to_owned()));
    }
    overrides.push(("BAREHAND_SHELL".into(), engine.command_name()));
    overrides.push(("POWERSHELL_TELEMETRY_OPTOUT".into(), "1".into()));
    overrides.extend(request.extra_env.iter().cloned());
    // A tool call has no human to dismiss an implicit pager. Apply these after policy and
    // per-call overrides; never modify the person's global git configuration.
    overrides.extend(["GIT_PAGER", "PAGER", "SYSTEMD_PAGER"].map(|key| (key.into(), "cat".into())));
    let environment = env_block(request.env_policy, &overrides);

    // Pipes. Both ends start inheritable, then the parent-only ends are made non-inheritable.
    let security = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: true.into(),
    };
    let mut out_read = HANDLE::default();
    let mut out_write = HANDLE::default();
    let mut in_read = HANDLE::default();
    let mut in_write = HANDLE::default();
    // SAFETY: all four pointers are valid out-parameters and the security descriptor is null.
    unsafe { CreatePipe(&mut out_read, &mut out_write, Some(&security), 64 * 1024) }.map_err(|error| {
        ShellError::Spawn {
            path: engine.path.clone(),
            message: format!("could not create the output pipe: {error}"),
        }
    })?;
    let out_read = OwnedHandle::new(out_read);
    let out_write = OwnedHandle::new(out_write);
    // SAFETY: valid pipe handles and security attributes.
    let in_pipe = unsafe { CreatePipe(&mut in_read, &mut in_write, Some(&security), 0) };
    if let Err(error) = in_pipe {
        return Err(ShellError::Spawn {
            path: engine.path.clone(),
            message: format!("could not create the input pipe: {error}"),
        });
    }
    let in_read = OwnedHandle::new(in_read);
    let in_write = OwnedHandle::new(in_write);
    // SAFETY: handles are live; only flags are changed.
    unsafe {
        SetHandleInformation(out_read.get(), 1, HANDLE_FLAGS(0)).map_err(|error| ShellError::Spawn {
            path: engine.path.clone(),
            message: format!("could not secure the output pipe: {error}"),
        })?;
        // The read end is the child's stdin and must stay inheritable; the parent-only write
        // end is what a parent would use to feed it.
        SetHandleInformation(in_write.get(), 1, HANDLE_FLAGS(0)).map_err(|error| ShellError::Spawn {
            path: engine.path.clone(),
            message: format!("could not secure the input pipe: {error}"),
        })?;
    }

    // SAFETY: a null job name creates an anonymous job.
    let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(|error| ShellError::Spawn {
        path: engine.path.clone(),
        message: format!("could not create a process job: {error}"),
    })?;
    let job = OwnedHandle::new(job);

    let inherited = [in_read.get(), out_write.get()];
    let mut attributes = HandleList::new(&inherited).map_err(|error| ShellError::Spawn {
        path: engine.path.clone(),
        message: format!("could not restrict inherited handles: {error}"),
    })?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = in_read.get();
    startup.StartupInfo.hStdOutput = out_write.get();
    startup.StartupInfo.hStdError = out_write.get();
    startup.lpAttributeList = attributes.get();
    let mut info = PROCESS_INFORMATION::default();
    let flags = CREATE_SUSPENDED.0 | CREATE_UNICODE_ENVIRONMENT.0 | CREATE_NO_WINDOW.0 | EXTENDED_STARTUPINFO_PRESENT.0;
    let creation = PROCESS_CREATION_FLAGS(flags);
    // SAFETY: pointers reference live buffers for the duration of the call. The child inherits
    // the pipe ends and starts suspended, so it can be placed in the job before running.
    let spawned = unsafe {
        CreateProcessW(
            PCWSTR(application.as_ptr()),
            Some(windows::core::PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            true,
            creation,
            Some(environment.as_ptr().cast::<c_void>()),
            PCWSTR(cwd.as_ptr()),
            &startup.StartupInfo,
            &mut info,
        )
    };
    if let Err(error) = spawned {
        return Err(ShellError::Spawn {
            path: engine.path.clone(),
            message: format!("could not start {}: {error}", engine.product),
        });
    }
    // The child owns its copies now. Closing the parent ends makes EOF and error propagation work.
    drop(out_write);
    drop(in_read);
    drop(in_write);
    let process = OwnedHandle::new(info.hProcess);
    let thread = OwnedHandle::new(info.hThread);
    // SAFETY: process is suspended and live; the job is live.
    if let Err(error) = unsafe { AssignProcessToJobObject(job.get(), process.get()) } {
        // SAFETY: terminate the just-created process so no orphan runs.
        unsafe {
            let _ = windows::Win32::System::Threading::TerminateProcess(process.get(), 1);
        }
        return Err(ShellError::Spawn {
            path: engine.path.clone(),
            message: format!("could not place the command in its job: {error}"),
        });
    }
    // SAFETY: the thread was created suspended.
    if unsafe { ResumeThread(thread.get()) } == u32::MAX {
        // SAFETY: terminate the process that could not start running.
        unsafe {
            let _ = TerminateJobObject(job.get(), 1);
        }
        return Err(ShellError::Spawn {
            path: engine.path.clone(),
            message: "could not resume the command's first thread".into(),
        });
    }

    let started = Instant::now();
    let mut cancelled = false;
    let mut output_bytes: u64 = 0;
    let mut buffer = [0u8; 32 * 1024];
    let mut pipe_open = true;
    let mut last_output = None;
    loop {
        if request.cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        let consumed = if pipe_open {
            let (open, consumed) = drain_available(out_read.get(), &mut buffer, on_chunk, &mut output_bytes);
            pipe_open = open;
            consumed
        } else {
            false
        };
        if consumed {
            last_output = Some(Instant::now());
        }
        // Poll promptly during output bursts so the writer is not stalled by a mostly empty
        // pipe. Quiet commands use a longer wait to avoid busy-polling for their whole lifetime.
        let wait = if consumed {
            0
        } else if last_output.is_some_and(|at| at.elapsed() < Duration::from_millis(50)) {
            1
        } else {
            25
        };
        // SAFETY: process is live.
        let state = unsafe { WaitForSingleObject(process.get(), wait) };
        if state == WAIT_OBJECT_0 {
            break;
        }
    }

    let mut killed = cancelled;
    if killed {
        // SAFETY: the job contains the command's process tree.
        unsafe {
            let _ = TerminateJobObject(job.get(), 1);
        }
        // SAFETY: bounded wait for cleanup.
        unsafe {
            WaitForSingleObject(process.get(), 2000);
        }
    }

    // Drain buffered bytes without waiting forever for background descendants. They and their
    // redirected logs survive a normal exit, as before; cancellation terminates the whole job.
    let mut drain_until = Instant::now()
        + if killed {
            Duration::from_millis(80)
        } else {
            Duration::from_millis(220)
        };
    while pipe_open && Instant::now() < drain_until {
        if !killed && request.cancel.is_cancelled() {
            cancelled = true;
            killed = true;
            // SAFETY: the job is live and still owns any surviving descendants.
            unsafe {
                let _ = TerminateJobObject(job.get(), 1);
            }
            drain_until = Instant::now() + Duration::from_millis(80);
        }
        let (open, consumed) = drain_available(out_read.get(), &mut buffer, on_chunk, &mut output_bytes);
        pipe_open = open;
        if open && !consumed {
            std::thread::sleep(Duration::from_millis(8));
        }
    }
    drop(out_read);

    let exit_code = if killed {
        None
    } else {
        let mut code = 0u32;
        // SAFETY: process is live and code is a valid out-parameter.
        match unsafe { GetExitCodeProcess(process.get(), &mut code) } {
            Ok(()) => Some(code as i32),
            Err(_) => None,
        }
    };
    let duration = started.elapsed();
    // Drop the process handles before the job so the job never outlives a live process handle.
    drop(thread);
    drop(process);
    drop(job);
    Ok(ShellResult {
        exit_code,
        killed,
        cancelled,
        duration,
        output_bytes,
    })
}

/// Build the shell tool's description for the model.
pub fn tool_description(cwd: &Path) -> String {
    format!("Run a PS script in {} and receive its output.", cwd.display())
}

/// Decode merged output bytes as UTF-8, replacing malformed sequences and stripping a leading BOM.
pub fn decode_output(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned()
}

/// A value-only environment for tests of the block builder.
#[cfg(test)]
fn environment_pairs(block: &[u16]) -> Vec<String> {
    let mut pairs = Vec::new();
    let mut current = Vec::new();
    for &unit in block {
        if unit == 0 {
            if current.is_empty() {
                break;
            }
            pairs.push(String::from_utf16_lossy(&current));
            current.clear();
        } else {
            current.push(unit);
        }
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_setup_disables_implicit_pagers_after_loading_profiles() {
        let setup = terminal_setup(None, "pager-test");
        let profiles = setup.find(". $__barehand_profile").unwrap();
        for key in ["GIT_PAGER", "PAGER", "SYSTEMD_PAGER"] {
            let assignment = format!("$env:{key} = 'cat'");
            assert!(setup.find(&assignment).is_some_and(|at| at > profiles), "{key}");
        }
    }

    #[test]
    fn quotes_follow_the_windows_argv_rules() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg("a b"), "\"a b\"");
        assert_eq!(quote_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_arg("a\\\"b c"), "\"a\\\\\\\"b c\"");
        assert_eq!(quote_arg("C:\\Program Files\\x"), "\"C:\\Program Files\\x\"");
    }

    #[test]
    fn the_environment_block_is_nul_terminated_and_sorted() {
        let block = env_block(None, &[("BAREHAND_TEST_VALUE".into(), "yes".into())]);
        let pairs = environment_pairs(&block);
        assert!(pairs.iter().any(|p| p == "BAREHAND_TEST_VALUE=yes"));
        let mut sorted = pairs.clone();
        sorted.sort_by_key(|p| p.split('=').next().unwrap_or("").to_ascii_uppercase());
        assert_eq!(pairs, sorted);
    }

    #[test]
    fn the_environment_policy_filters_and_adds_variables_before_overrides() {
        let base = vec![
            (OsString::from("PATH"), OsString::from("C:\\bin")),
            (OsString::from("OPENAI_API_KEY"), OsString::from("secret")),
            (OsString::from("DROP_ME"), OsString::from("2")),
        ];
        let policy = ShellEnvironmentPolicy {
            inherit: barehand_core::config::EnvInherit::All,
            ignore_default_excludes: false,
            exclude: vec!["DROP_*".into()],
            include_only: Vec::new(),
            set: BTreeMap::from([("SET_BY_POLICY".into(), "3".into())]),
        };
        let block = env_block_from(
            base,
            Some(&policy),
            &[("SET_BY_POLICY".into(), "5".into()), ("OVERRIDE".into(), "4".into())],
        );
        let pairs = environment_pairs(&block);
        assert!(pairs.iter().any(|p| p == "PATH=C:\\bin"));
        assert!(!pairs.iter().any(|p| p.starts_with("OPENAI_API_KEY=")));
        assert!(!pairs.iter().any(|p| p.starts_with("DROP_ME=")));
        assert!(pairs.iter().any(|p| p == "SET_BY_POLICY=5"));
        assert!(pairs.iter().any(|p| p == "OVERRIDE=4"));
    }

    #[test]
    fn decode_output_strips_a_bom_and_replaces_bad_utf8() {
        let bytes = [0xEF, 0xBB, 0xBF, b'o', b'k', 0xFF];
        assert_eq!(decode_output(&bytes), "ok\u{FFFD}");
    }

    #[test]
    fn the_description_is_the_short_ps_sentence() {
        let text = tool_description(Path::new(r"C:\work"));
        assert_eq!(text, r"Run a PS script in C:\work and receive its output.");
    }

    #[test]
    fn a_missing_interpreter_is_a_spawn_error() {
        let engine = ShellInstance {
            id: "missing".into(),
            category: barehand_core::script::ScriptCategory::PowerShell,
            product: "PowerShell".into(),
            path: PathBuf::from(r"C:\definitely\not\here\pwsh.exe"),
            version: "7.0".into(),
            arch: "ARM64".into(),
            native: true,
        };
        let cancel = CancelToken::new();
        let request = RunRequest {
            engine: &engine,
            command: "Write-Output hi",
            cwd: &std::env::temp_dir(),
            cancel: &cancel,
            session_id: None,
            extra_env: &[],
            env_policy: None,
        };
        let error = run(&request, &mut |_| {}).unwrap_err();
        assert!(matches!(error, ShellError::Spawn { .. }));
    }
}
