param(
    [ValidateSet('Inspect', 'RoundTrip')]
    [string]$Mode = 'Inspect'
)

$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class DshAntigravityCred {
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

function Get-Sha256Hex([byte[]]$Bytes) {
    return [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($Bytes))
}

function Get-MaskedEmail([string]$Email) {
    if ($Email.Length -lt 4 -or -not $Email.Contains('@')) { return '<none>' }
    $at = $Email.IndexOf('@')
    return $Email.Substring(0, [Math]::Min(2, $at)) + '***' + $Email.Substring($at)
}

# 官方新版桌面端当前使用的凭据槽。脚本只改这一条（以及 RoundTrip 的原样写回）。
$target = 'gemini:antigravity-unified'
$user = ''
[uint32]$persist = 0
[uint32]$type = 0
$before = [DshAntigravityCred]::ReadBlob($target, [ref]$user, [ref]$persist, [ref]$type)
$beforeHash = Get-Sha256Hex $before
$json = [Text.Encoding]::UTF8.GetString($before) | ConvertFrom-Json
$email = [string]$json.id_token_email
$token = $json.token

Write-Output "target=$target"
Write-Output "user=$user persist=$persist type=$type bytes=$($before.Length)"
Write-Output "account=$(Get-MaskedEmail $email) expiry=$($token.expiry)"
Write-Output "sha256_before=$beforeHash"

if ($Mode -eq 'RoundTrip') {
    # 用同一份 Blob 写回同一个 target，不修改账号内容；用于验证 CredWriteW 写回链路与读回一致性。
    [DshAntigravityCred]::WriteBlob($target, $user, $before, $persist, $type)
    $after = [DshAntigravityCred]::ReadBlob($target, [ref]$user, [ref]$persist, [ref]$type)
    $afterHash = Get-Sha256Hex $after
    $afterJson = [Text.Encoding]::UTF8.GetString($after) | ConvertFrom-Json
    Write-Output "sha256_after=$afterHash"
    Write-Output "roundtrip_identical=$($beforeHash -eq $afterHash)"
    Write-Output "account_after=$(Get-MaskedEmail ([string]$afterJson.id_token_email))"
    if ($beforeHash -ne $afterHash) { throw 'Credential round-trip changed the blob' }
}
