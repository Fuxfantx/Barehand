//! Media Foundation runs on the requesting worker. No temporary files or child processes.
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use barehand_core::CancelToken;
use windows::Win32::Foundation::{E_ABORT, E_FAIL, E_INVALIDARG};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::core::{HSTRING, Interface, Result};

use crate::system;

pub const MAX_BYTES: usize = 20_000_000;
const RATE: u32 = 24_000;
const HEADER: usize = 44;

struct Media;
impl Drop for Media {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

fn with_media<T>(work: impl FnOnce() -> Result<T>) -> std::result::Result<T, String> {
    let _com = system::apartment(COINIT_MULTITHREADED)?;
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| e.to_string())?;
    let _media = Media;
    work().map_err(|e| e.to_string())
}

/// Resolve the item synchronously on the worker. MFPlay still transitions asynchronously.
/// Dropping the command channel releases even a paused clip.
pub fn play(path: &Path, playing: Receiver<bool>, cancel: &CancelToken) -> std::result::Result<(), String> {
    if cancel.is_cancelled() {
        return Ok(());
    }
    if !path.is_absolute() || !path.is_file() {
        return Err("Audio file unavailable".into());
    }
    let url = HSTRING::from(path.as_os_str());
    with_media(|| unsafe {
        let mut player = None;
        MFPCreateMediaPlayer(
            windows::core::PCWSTR::null(),
            false,
            MFP_OPTION_FREE_THREADED_CALLBACK,
            None,
            None,
            Some(&mut player),
        )?;
        let player = player.ok_or(E_FAIL)?;
        let result = (|| {
            let mut item = None;
            player.CreateMediaItemFromURL(&url, true, 0, Some(&mut item))?;
            player.SetMediaItem(&item.ok_or(E_FAIL)?)?;
            // SetMediaItem queues topology resolution. Do not race Play/Pause against
            // the empty player, particularly while Windows is waking an endpoint.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while player.GetState()? == MFP_MEDIAPLAYER_STATE_EMPTY {
                if cancel.wait_timeout(Duration::from_millis(10)) {
                    return Ok(());
                }
                if std::time::Instant::now() >= deadline {
                    return Err(E_FAIL.into());
                }
            }
            transport(&player, playing, cancel)
        })();
        let _ = player.Shutdown();
        result
    })
}

fn transport(player: &IMFPMediaPlayer, playing: Receiver<bool>, cancel: &CancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Ok(());
    }
    unsafe {
        player.Play()?;
    }
    let mut active = true;
    let mut started = false;
    let mut waiting = 0;
    while !cancel.is_cancelled() {
        let command = if active {
            playing.recv_timeout(Duration::from_millis(100))
        } else {
            playing.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match command {
            Ok(next) => {
                unsafe { if next { player.Play()? } else { player.Pause()? } }
                active = next;
                if next {
                    started = false;
                    waiting = 0;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                let state = unsafe { player.GetState()? };
                if state == MFP_MEDIAPLAYER_STATE_PLAYING {
                    started = true;
                } else if started {
                    break;
                } else {
                    waiting += 1; // A very short clip can finish between two polls.
                    if state == MFP_MEDIAPLAYER_STATE_STOPPED && waiting >= 10 {
                        break;
                    }
                    if waiting > 30 {
                        return Err(E_FAIL.into());
                    }
                }
            }
        }
    }
    Ok(())
}

/// Decode just the first audio stream. The source is an immutable transcript snapshot,
/// never the possibly changed (or missing) local path recorded alongside it.
pub fn wav(bytes: &[u8], mime: &str, cancel: &CancelToken) -> std::result::Result<Vec<u8>, String> {
    if bytes.is_empty() || bytes.len() > MAX_BYTES || cancel.is_cancelled() {
        return Err("Invalid or cancelled audio input".into());
    }
    with_media(|| unsafe {
        let stream = SHCreateMemStream(Some(bytes)).ok_or(E_FAIL)?;
        let source = MFCreateMFByteStreamOnStreamEx(&stream)?;
        let attributes: IMFAttributes = source.cast()?;
        attributes.SetString(&MF_BYTESTREAM_CONTENT_TYPE, &HSTRING::from(mime))?;
        let reader = MFCreateSourceReaderFromByteStream(&source, None)?;
        let audio = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(audio, true)?;
        let pcm = MFCreateMediaType()?;
        pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        pcm.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        pcm.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
        pcm.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1)?;
        pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 2)?;
        pcm.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * 2)?;
        reader.SetCurrentMediaType(audio, None, &pcm)?;
        let mut out = vec![0; HEADER];
        let mut stalled = 0;
        loop {
            if cancel.is_cancelled() {
                return Err(E_ABORT.into());
            }
            let mut sample = None;
            let mut flags = 0;
            reader.ReadSample(audio, 0, None, Some(&mut flags), None, Some(&mut sample))?;
            if flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0) as u32 != 0 {
                return Err(E_FAIL.into());
            }
            let before = out.len();
            if let Some(sample) = sample {
                let buffer = sample.ConvertToContiguousBuffer()?;
                let mut data = std::ptr::null_mut();
                let mut len = 0;
                buffer.Lock(&mut data, None, Some(&mut len))?;
                let len = len as usize;
                if len > MAX_BYTES - before || data.is_null() || !len.is_multiple_of(2) {
                    buffer.Unlock()?;
                    return Err(E_INVALIDARG.into());
                }
                // Lock guarantees `len` readable bytes until Unlock. Never trust a duration
                // or preallocate based on compressed-container metadata.
                out.extend_from_slice(std::slice::from_raw_parts(data, len));
                buffer.Unlock()?;
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            stalled = if out.len() == before { stalled + 1 } else { 0 };
            if stalled > 128 {
                return Err(E_FAIL.into());
            }
        }
        if out.len() == HEADER {
            return Err(E_INVALIDARG.into());
        }
        header(&mut out, RATE);
        Ok(out)
    })
}

fn header(out: &mut [u8], rate: u32) {
    let len = out.len() as u32;
    out[..HEADER]
        .copy_from_slice(b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\0\0\0\0\0\0\0\0\x02\0\x10\0data\0\0\0\0");
    out[4..8].copy_from_slice(&(len - 8).to_le_bytes());
    out[24..28].copy_from_slice(&rate.to_le_bytes());
    out[28..32].copy_from_slice(&(rate * 2).to_le_bytes());
    out[40..44].copy_from_slice(&(len - HEADER as u32).to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_resamples_and_muxes_in_memory() {
        let mut silence = vec![0; HEADER + 2 * 44100];
        header(&mut silence, 44100);
        let cancel = CancelToken::new();
        let converted = wav(&silence, "audio/wav", &cancel).unwrap();
        assert!(converted.len().abs_diff(HEADER + 2 * RATE as usize) < 500);
        assert_eq!(&converted[24..28], &RATE.to_le_bytes());
        assert_eq!(&converted[40..44], &((converted.len() - HEADER) as u32).to_le_bytes());
        assert!(wav(b"broken", "audio/mpeg", &cancel).is_err());
        cancel.cancel();
        assert!(wav(&silence, "audio/wav", &cancel).is_err());
    }
}
#[cfg(test)]
#[test]
#[ignore = "requires a Windows audio endpoint"]
fn silent_player_pauses_resumes_and_reaches_eof() {
    use std::sync::mpsc;
    let path = std::env::temp_dir().join(format!("barehand-silence-{}.wav", std::process::id()));
    let mut silence = vec![0; HEADER + RATE as usize * 2];
    header(&mut silence, RATE);
    std::fs::write(&path, silence).unwrap();
    let (send, commands) = mpsc::channel();
    let (done, wait) = mpsc::channel();
    let input = path.clone();
    let job = std::thread::spawn(move || done.send(play(&input, commands, &CancelToken::new())).unwrap());
    std::thread::sleep(Duration::from_millis(400));
    let _ = send.send(false);
    let paused = wait.recv_timeout(Duration::from_millis(1100));
    let _ = send.send(true);
    let finished = wait.recv_timeout(Duration::from_secs(4));
    drop(send);
    job.join().unwrap();
    let _ = std::fs::remove_file(path);
    assert_eq!(paused, Err(RecvTimeoutError::Timeout));
    assert_eq!(finished, Ok(Ok(())));
}
