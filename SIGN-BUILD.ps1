# Optional Authenticode signing with a caller-supplied local CA. Does not install certificates.
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $InputExe,
    [Parameter(Mandatory)] [string] $OutputExe,
    [Parameter(Mandatory)] [string] $RootCertificate,
    [Parameter(Mandatory)] [string] $RootKey,
    [Parameter(Mandatory)] [string] $LeafProfile,
    [Parameter(Mandatory)] [ValidatePattern('^[a-fA-F0-9]{64}$')] [string] $RootSha256,
    [string] $SignTool = 'signtool.exe',
    [string] $OpenSSL = 'openssl.exe',
    [string] $TimestampUrl = 'http://timestamp.digicert.com'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$source = (Resolve-Path -LiteralPath $InputExe).ProviderPath
$destination = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputExe)
$key = (Resolve-Path -LiteralPath $RootKey).ProviderPath
$ca = (Resolve-Path -LiteralPath $RootCertificate).ProviderPath
$profileFile = (Resolve-Path -LiteralPath $LeafProfile).ProviderPath
$sign = (Get-Command $SignTool -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
$ssl = (Get-Command $OpenSSL -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
if ([IO.Path]::GetExtension($destination) -ine '.exe' -or (Test-Path -LiteralPath $destination)) {
    throw 'Choose a new .exe destination. Existing files are never overwritten.'
}
# An EXE inheriting low integrity cannot write a normal user profile, even when signed.
$folder = [IO.Path]::GetDirectoryName($destination)
$labels = & "$env:SystemRoot\System32\icacls.exe" $folder
if ($LASTEXITCODE) { throw 'Cannot inspect the output directory.' }
if ($labels -match '(?:Mandatory Label\\(?:Low Mandatory Level|Untrusted Mandatory Level)|S-1-16-(?:0|4096)):\S*\(OI\)') {
    throw 'This directory assigns low integrity to executables. Choose a normal user directory outside the workspace.'
}
if ((Get-AuthenticodeSignature -LiteralPath $source).Status -ne 'NotSigned') {
    throw 'Expected an unsigned input. Finish compression before signing.'
}
$root = [Security.Cryptography.X509Certificates.X509Certificate2]::new($ca)
$sha = [Security.Cryptography.SHA256]::Create()
try {
    $fingerprint = [BitConverter]::ToString($sha.ComputeHash($root.RawData)).Replace('-', '')
} finally { $sha.Dispose() }
if ($fingerprint -ne $RootSha256) { throw 'Unexpected root certificate.' }

# Use only a fresh directory under the current account's temporary folder.
# Current-user access only, and keep the leaf key encrypted even here.
$tempRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$name = 'barehand-sign-' + [Guid]::NewGuid().ToString('N')
$work = (New-Item -ItemType Directory -Path (Join-Path $tempRoot $name)).FullName
$leafKey = Join-Path $work 'leaf.key'
$csr = Join-Path $work 'leaf.csr'
$leaf = Join-Path $work 'leaf.crt'
$pfx = Join-Path $work 'leaf.pfx'
$candidate = Join-Path $work 'barehand.exe'
$passwordName = 'BAREHAND_SIGN_' + [Guid]::NewGuid().ToString('N')
$password = [Guid]::NewGuid().ToString('N') + [Guid]::NewGuid().ToString('N')
try {
    $acl = Get-Acl -LiteralPath $work
    $acl.SetAccessRuleProtection($true, $false)
    $owner = [Security.Principal.WindowsIdentity]::GetCurrent().User
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
        $owner, 'FullControl', 'ContainerInherit, ObjectInherit', 'None', 'Allow'))
    Set-Acl -LiteralPath $work -AclObject $acl
    [Environment]::SetEnvironmentVariable($passwordName, $password, 'Process')
    & $ssl req -new -newkey rsa:3072 -sha256 -batch -config $profileFile `
        -keyout $leafKey -passout "env:$passwordName" -out $csr
    if ($LASTEXITCODE) { throw 'Could not generate the leaf request.' }
    $serial = '0x' + [Guid]::NewGuid().ToString('N')
    & $ssl x509 -req -in $csr -CA $ca -CAkey $key -set_serial $serial -days 1 -sha256 `
        -extfile $profileFile -extensions v3_leaf -out $leaf
    if ($LASTEXITCODE) { throw 'The root did not issue a leaf.' }
    & $ssl verify -CAfile $ca $leaf
    if ($LASTEXITCODE) { throw 'The leaf does not chain to the project root.' }
    & $ssl pkcs12 -export -inkey $leafKey -in $leaf -certfile $ca -out $pfx `
        -passin "env:$passwordName" -passout "env:$passwordName" -name 'Local code signing'
    if ($LASTEXITCODE) { throw 'Could not prepare the signing container.' }
    [Environment]::SetEnvironmentVariable($passwordName, $null, 'Process')
    [IO.File]::Copy($source, $candidate, $false)
    & $sign sign /fd SHA256 /f $pfx /p $password /d Barehand $candidate
    if ($LASTEXITCODE) { throw 'Authenticode signing failed.' }
    & $sign timestamp /tr $TimestampUrl /td SHA256 $candidate
    if ($LASTEXITCODE) { throw 'RFC 3161 timestamping failed. No output was written.' }
    & $sign verify /pa /all /tw /v $candidate
    if ($LASTEXITCODE) { throw 'Windows did not validate the timestamped signature.' }
    $auth = Get-AuthenticodeSignature -LiteralPath $candidate
    $issued = [Security.Cryptography.X509Certificates.X509Certificate2]::new($leaf)
    if ($auth.Status -ne 'Valid' -or !$auth.TimeStamperCertificate -or
        $auth.SignerCertificate.Thumbprint -ne $issued.Thumbprint -or
        ($issued.NotAfter - $issued.NotBefore).TotalHours -ne 24) {
        throw 'The verified signer, validity interval or timestamp did not match.'
    }
    [IO.File]::Copy($candidate, $destination, $false)
    Get-FileHash -Algorithm SHA256 -LiteralPath $destination
} finally {
    [Environment]::SetEnvironmentVariable($passwordName, $null, 'Process')
    $password = $null
    $actual = (Resolve-Path -LiteralPath $work).ProviderPath
    if ($actual -ne [IO.Path]::GetFullPath((Join-Path $tempRoot $name)) -or
        [IO.Path]::GetFileName($actual) -notmatch '^barehand-sign-[0-9a-f]{32}$' -or
        ((Get-Item -LiteralPath $actual).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'Unexpected signing directory. Refusing automatic cleanup.'
    }
    Remove-Item -LiteralPath $actual -Recurse -Force
}
