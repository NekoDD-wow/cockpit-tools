param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('Snapshot', 'Apply')]
    [string]$Mode,
    [Parameter(Mandatory = $true)]
    [string]$Path
)

$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class DshAntigravitySwitch {
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct CREDENTIAL {
        public uint Flags;
        public uint Type;
        public IntPtr TargetName;
        public IntPtr Comment;
        public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten;
        public uint CredentialBlobSize;
        public IntPtr CredentialBlob;
        public uint Persist;
        public uint AttributeCount;
        public IntPtr Attributes;
        public IntPtr TargetAlias;
        public IntPtr UserName;
    }

    [DllImport("advapi32.dll", EntryPoint = "CredReadW", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool CredRead(string target, uint type, uint flags, out IntPtr credPtr);

    [DllImport("advapi32.dll", EntryPoint = "CredWriteW", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool CredWrite(ref CREDENTIAL credential, uint flags);

    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool CredFree(IntPtr buffer);

    public static byte[] ReadBlob(string target, out string user, out uint persist, out uint type) {
        IntPtr p;
        user = "";
        persist = 0;
        type = 0;
        if (!CredRead(target, 1, 0, out p)) {
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        }
        try {
            CREDENTIAL c = (CREDENTIAL)Marshal.PtrToStructure(p, typeof(CREDENTIAL));
            byte[] b = new byte[c.CredentialBlobSize];
            if (b.Length > 0) Marshal.Copy(c.CredentialBlob, b, 0, b.Length);
            user = c.UserName == IntPtr.Zero ? "" : Marshal.PtrToStringUni(c.UserName);
            persist = c.Persist;
            type = c.Type;
            return b;
        } finally {
            CredFree(p);
        }
    }

    public static void WriteBlob(string target, string user, byte[] blob, uint persist, uint type) {
        IntPtr t = Marshal.StringToHGlobalUni(target);
        IntPtr u = Marshal.StringToHGlobalUni(user ?? "");
        IntPtr b = Marshal.AllocHGlobal(blob.Length);
        try {
            if (blob.Length > 0) Marshal.Copy(blob, 0, b, blob.Length);
            CREDENTIAL c = new CREDENTIAL();
            c.Flags = 0;
            c.Type = type;
            c.TargetName = t;
            c.Comment = IntPtr.Zero;
            c.CredentialBlobSize = (uint)blob.Length;
            c.CredentialBlob = b;
            c.Persist = persist;
            c.AttributeCount = 0;
            c.Attributes = IntPtr.Zero;
            c.TargetAlias = IntPtr.Zero;
            c.UserName = u;
            if (!CredWrite(ref c, 0)) {
                throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
            }
        } finally {
            Marshal.FreeHGlobal(b);
            Marshal.FreeHGlobal(u);
            Marshal.FreeHGlobal(t);
        }
    }
}
'@

$target = 'gemini:antigravity-unified'
$scopeFile = Join-Path $env:APPDATA 'Antigravity\credential-user-scope'
$storageFile = Join-Path $env:APPDATA 'Antigravity\app_storage.json'
$unifiedSessionFile = Join-Path $env:USERPROFILE '.gemini\antigravity-unified-session'

function Get-MaskedEmail([string]$Email) {
    if ($Email.Length -lt 4 -or -not $Email.Contains('@')) { return '<none>' }
    $at = $Email.IndexOf('@')
    return $Email.Substring(0, [Math]::Min(2, $at)) + '***' + $Email.Substring($at)
}

if ($Mode -eq 'Snapshot') {
    if (Test-Path -LiteralPath $Path) { throw "Snapshot path already exists: $Path" }
    New-Item -ItemType Directory -Path $Path -Force | Out-Null
    $user = ''
    [uint32]$persist = 0
    [uint32]$type = 0
    $blob = [DshAntigravitySwitch]::ReadBlob($target, [ref]$user, [ref]$persist, [ref]$type)
    $json = [Text.Encoding]::UTF8.GetString($blob) | ConvertFrom-Json
    $record = [ordered]@{
        target = $target
        user_name = $user
        persist = $persist
        type = $type
        blob_base64 = [Convert]::ToBase64String($blob)
        sha256 = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($blob))
        account = Get-MaskedEmail ([string]$json.id_token_email)
    }
    $record | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $Path 'unified-credential.json') -Encoding utf8
    if (Test-Path -LiteralPath $scopeFile) {
        Copy-Item -LiteralPath $scopeFile -Destination (Join-Path $Path 'credential-user-scope.txt') -Force
    }
    if (Test-Path -LiteralPath $storageFile) {
        Copy-Item -LiteralPath $storageFile -Destination (Join-Path $Path 'app_storage.json') -Force
    }
    $sessionMarkerPresent = Test-Path -LiteralPath $unifiedSessionFile
    if ($sessionMarkerPresent) {
        Copy-Item -LiteralPath $unifiedSessionFile -Destination (Join-Path $Path 'antigravity-unified-session') -Force
    }
    Write-Output "snapshot=$Path account=$($record.account) bytes=$($blob.Length) sha256=$($record.sha256) unified_session_marker=$sessionMarkerPresent"
    return
}

$record = Get-Content -LiteralPath (Join-Path $Path 'unified-credential.json') -Raw | ConvertFrom-Json
$blob = [Convert]::FromBase64String([string]$record.blob_base64)
$json = [Text.Encoding]::UTF8.GetString($blob) | ConvertFrom-Json
$hash = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($blob))
if ($hash -ne $record.sha256) { throw 'Snapshot credential hash mismatch' }
if ($record.target -ne $target) { throw "Unexpected snapshot target: $($record.target)" }

[DshAntigravitySwitch]::WriteBlob(
    $target,
    [string]$record.user_name,
    $blob,
    [uint32]$record.persist,
    [uint32]$record.type
)
# Align with antigravity_desktop_storage::clear_credential_user_scope():
# Never restore a potentially stale credential-user-scope pointer from an old snapshot;
# remove any stale pointer so Antigravity Desktop resolves the applied login on startup.
$scopeCandidates = @(
    $scopeFile,
    (Join-Path $env:APPDATA 'Antigravity IDE\credential-user-scope')
)
$scopeRemoved = 0
foreach ($candidateScope in $scopeCandidates) {
    if (Test-Path -LiteralPath $candidateScope) {
        Remove-Item -LiteralPath $candidateScope -Force
        $scopeRemoved++
    }
}
$sessionSnapshot = Join-Path $Path 'antigravity-unified-session'
$sessionMarkerSource = 'present'
if (Test-Path -LiteralPath $sessionSnapshot) {
    Copy-Item -LiteralPath $sessionSnapshot -Destination $unifiedSessionFile -Force
    $sessionMarkerSource = 'snapshot'
} elseif (-not (Test-Path -LiteralPath $unifiedSessionFile)) {
    New-Item -ItemType Directory -Path (Split-Path $unifiedSessionFile) -Force | Out-Null
    New-Item -ItemType File -Path $unifiedSessionFile -Force | Out-Null
    $sessionMarkerSource = 'created'
}
if (-not (Test-Path -LiteralPath $unifiedSessionFile)) {
    throw "Unified session marker missing after apply: $unifiedSessionFile"
}
Write-Output "applied=$Path account=$(Get-MaskedEmail ([string]$json.id_token_email)) sha256=$hash unified_session_marker=$sessionMarkerSource credential_user_scope_removed=$scopeRemoved"
