param([switch]$LocalCopy)
$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$exePath = Join-Path $repoRoot "src-tauri\target\release\liteskydive.exe"
$workDir = Split-Path -Parent $exePath

if (-not (Test-Path $exePath)) {
    throw "未找到可执行文件: $exePath"
}

$desktop = [Environment]::GetFolderPath("Desktop")
if ($LocalCopy) {
    $desktop = Join-Path $repoRoot "shortcuts.local"
    [void][IO.Directory]::CreateDirectory($desktop)
}
$lnkPath = Join-Path $desktop "LiteSkydive.lnk"
$iconDir = if ($LocalCopy) { $desktop } else {
    Join-Path ([Environment]::GetFolderPath("LocalApplicationData")) "LiteSkydive\Icons"
}
[void][IO.Directory]::CreateDirectory($iconDir)
$sourceIcon = Join-Path $repoRoot "src-tauri\icons\icon.ico"
function Get-LiteSkydiveIconHash([string]$path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return [BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($path))).Replace("-", "") }
    finally { $sha.Dispose() }
}
$hash = (Get-LiteSkydiveIconHash $sourceIcon).Substring(0,12)
$icon = Join-Path $iconDir "LiteSkydive-$hash.ico"
if (!(Test-Path -LiteralPath $icon) -or (Get-LiteSkydiveIconHash $icon) -ne (Get-LiteSkydiveIconHash $sourceIcon)) {
    Copy-Item -LiteralPath $sourceIcon -Destination $icon -Force
}
$wsh = New-Object -ComObject WScript.Shell
function Confirm-LiteSkydiveShortcut([string]$path) {
    $saved = $wsh.CreateShortcut($path)
    if ($saved.TargetPath -ne $exePath -or $saved.IconLocation -ne "$icon,0" -or $saved.WorkingDirectory -ne $workDir) {
        throw "快捷方式校验失败 $path"
    }
}

$stage = Join-Path $iconDir ("LiteSkydive-" + [guid]::NewGuid() + ".lnk")
try {
    $sc = $wsh.CreateShortcut($stage)
    $sc.TargetPath = $exePath
    $sc.WorkingDirectory = $workDir
    $sc.Description = "LiteSkydive - 实时多模态桌面操控助手"
    $sc.IconLocation = "$icon,0"
    $sc.Save()
    Confirm-LiteSkydiveShortcut $stage
    if (Test-Path -LiteralPath $lnkPath) {
        $old = $wsh.CreateShortcut($lnkPath)
        if ($old.TargetPath -ne $exePath -or $old.Arguments) {
            throw "已有快捷方式指向其他程序或包含自定义参数，已保留原文件。"
        }
    }
    Copy-Item -LiteralPath $stage -Destination $lnkPath -Force
    Confirm-LiteSkydiveShortcut $lnkPath
} finally {
    if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage }
}
Write-Output "ICON_VERIFIED: $icon"
if (-not ('LiteSkydiveShellNotify' -as [type])) {
    Add-Type @"
using System.Runtime.InteropServices;
public class LiteSkydiveShellNotify {
    [DllImport("shell32.dll", CharSet=CharSet.Unicode)]
    public static extern void SHChangeNotify(int eventId, uint flags, string path, System.IntPtr unused);
}
"@
}
[LiteSkydiveShellNotify]::SHChangeNotify(0x2000, 0x2005, $lnkPath, [IntPtr]::Zero)
[LiteSkydiveShellNotify]::SHChangeNotify(0x1000, 0x2005, $desktop, [IntPtr]::Zero)
$fi = Get-Item $exePath
Write-Output "SHORTCUT_UPDATED: $lnkPath -> $exePath (BuildTime: $($fi.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss')))"
