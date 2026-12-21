<#
  Feihe IME - IMM32 (legacy IME) compatibility layer registration.  ** admin required **

  What it does:
    1. Copies feihe.dll (64-bit) to %WINDIR%\System32\feihe_ime.dll and feihe32.dll
       (32-bit) to %WINDIR%\SysWOW64\feihe_ime.dll.
       WOW64 filesystem redirection makes a 32-bit host load the SysWOW64 copy while
       64-bit hosts load the System32 one -- same file name, one registry value.
    2. Writes the keyboard-layout key
         HKLM\SYSTEM\CurrentControlSet\Control\Keyboard Layouts\E0F10804
       (Layout Text / Layout File / IME File).
    3. Adds the KLID to the current user's keyboard list via
       input.dll!InstallLayoutOrTip("E0F10804", 0)  (same entry point install_tip.ps1
       uses for the TSF profile).
    4. -Uninstall reverses all of the above.

  Why the DLL has to live in System32/SysWOW64: imm32 loads the IME by the bare file
  name in the "IME File" value (LoadLibrary from the system directory). A full path
  there is not something we want to rely on, and a single path could not serve both
  32-bit and 64-bit hosts anyway.

  This file is UTF-8 WITH BOM on purpose (PowerShell 5.1 needs it for Chinese text).
  Do not re-save as plain UTF-8.
#>
param(
    [string]$DllPath = '',
    [string]$DllPath32,
    [switch]$CheckOnly,
    [switch]$Uninstall
)

$ErrorActionPreference = 'Stop'

# -- must run as 64-bit PowerShell (System32 vs SysWOW64 paths, WOW64 redirection) --
if ([IntPtr]::Size -eq 4 -and $env:PROCESSOR_ARCHITEW6432) {
    $ps64 = Join-Path $env:WINDIR 'Sysnative\WindowsPowerShell\v1.0\powershell.exe'
    if (Test-Path $ps64) {
        $a = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"",
               '-DllPath', "`"$DllPath`"")
        if ($DllPath32) { $a += @('-DllPath32', "`"$DllPath32`"") }
        if ($CheckOnly) { $a += '-CheckOnly' }
        if ($Uninstall) { $a += '-Uninstall' }
        & $ps64 @a
        exit $LASTEXITCODE
    }
}

$Klid        = 'E0F10804'
$LayoutsRoot = 'HKLM:\SYSTEM\CurrentControlSet\Control\Keyboard Layouts'
$KeyPath     = Join-Path $LayoutsRoot $Klid
$ImeFile     = 'feihe_ime.dll'
$LayoutName  = '飞鹤拼音 (兼容)'
$Sys32       = Join-Path $env:WINDIR 'System32'
$SysWOW64    = Join-Path $env:WINDIR 'SysWOW64'
$Dst64       = Join-Path $Sys32 $ImeFile
$Dst32       = Join-Path $SysWOW64 $ImeFile

$sig = @"
using System;
using System.Runtime.InteropServices;
public static class FeiheImeInput {
    [DllImport("input.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool InstallLayoutOrTip(string psz, uint dwFlags);
}
"@
if (-not ('FeiheImeInput' -as [type])) { Add-Type -TypeDefinition $sig }

# -- 0. Uninstall body --------------------------------------------------
if ($Uninstall) {
    Write-Host "[ime32] removing legacy IMM32 layout $Klid"
    $ok = [FeiheImeInput]::InstallLayoutOrTip("0804:$Klid", 1)   # ILOT_UNINSTALL
    if ($ok) { Write-Host "  InstallLayoutOrTip(ILOT_UNINSTALL) => OK" }
    else { Write-Host "  InstallLayoutOrTip(ILOT_UNINSTALL) => failed (registry cleanup follows)" }

    if (Test-Path -LiteralPath $KeyPath) {
        Remove-Item -LiteralPath $KeyPath -Recurse -Force
        Write-Host "  removed $KeyPath"
    }
    foreach ($f in @($Dst64, $Dst32)) {
        if (Test-Path -LiteralPath $f) {
            try {
                Remove-Item -LiteralPath $f -Force
                Write-Host "  removed $f"
            } catch {
                Write-Host "  [warn] could not remove $f (in use?)" -ForegroundColor Yellow
            }
        }
    }
    exit 0
}

# -- 1. Sanity checks ---------------------------------------------------
if (-not $DllPath) { throw '-DllPath is required for install/check' }
if (-not (Test-Path -LiteralPath $DllPath)) { throw "DLL not found: $DllPath" }
$DllPath = (Resolve-Path -LiteralPath $DllPath).Path
if ($DllPath32) {
    if (-not (Test-Path -LiteralPath $DllPath32)) { throw "32-bit DLL not found: $DllPath32" }
    $DllPath32 = (Resolve-Path -LiteralPath $DllPath32).Path
}

if ($CheckOnly) {
    $need = New-Object System.Collections.Generic.List[string]
    foreach ($pair in @(@($Dst64, $DllPath), @($Dst32, $DllPath32))) {
        $dst, $src = $pair
        if (-not $src) { continue }
        if (-not (Test-Path -LiteralPath $dst)) { $need.Add("missing $dst") }
        elseif ((Get-Item -LiteralPath $dst).Length -ne (Get-Item -LiteralPath $src).Length) {
            $need.Add("stale $dst")
        }
    }
    if (-not (Test-Path -LiteralPath $KeyPath)) { $need.Add("missing $KeyPath") }
    else {
        $p = Get-ItemProperty -LiteralPath $KeyPath -ErrorAction SilentlyContinue
        if ($p.'IME File' -ne $ImeFile) { $need.Add("bad IME File in $KeyPath") }
        if ($p.'Layout Text' -ne $LayoutName) { $need.Add("bad Layout Text in $KeyPath") }
    }
    if ($need.Count -eq 0) {
        Write-Host "[ime32] OK"
        exit 0
    }
    foreach ($n in $need) { Write-Host "[ime32] need fix: $n" }
    exit 3
}

# -- 2. Deploy the IME copies to System32 / SysWOW64 -------------------
function Copy-Or-Rename($src, $dst) {
    try {
        Copy-Item -LiteralPath $src -Destination $dst -Force
        return $true
    } catch {
        # 被某个进程映射着：Windows 允许把已映射文件改名，然后再拷新的
        $old = $dst + '.old'
        try {
            if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue }
            if (Test-Path -LiteralPath $dst) { Move-Item -LiteralPath $dst -Destination $old -Force }
            Copy-Item -LiteralPath $src -Destination $dst -Force
            return $true
        } catch {
            Write-Host "  [warn] failed to deploy $dst : $_" -ForegroundColor Yellow
            return $false
        }
    }
}

if (-not (Copy-Or-Rename $DllPath $Dst64)) { throw "failed to deploy $Dst64" }
Write-Host "[ime32] deployed $Dst64"
if ($DllPath32) {
    if (-not (Copy-Or-Rename $DllPath32 $Dst32)) { throw "failed to deploy $Dst32" }
    Write-Host "[ime32] deployed $Dst32"
} else {
    Write-Host "[ime32] no 32-bit DLL given: 32-bit hosts (old IE) cannot use the IMM32 layout" -ForegroundColor Yellow
}

# -- 3. Keyboard-layout registry key -----------------------------------
New-Item -Path $KeyPath -Force | Out-Null
New-ItemProperty -LiteralPath $KeyPath -Name 'Layout Text' -Value $LayoutName -PropertyType String -Force | Out-Null
New-ItemProperty -LiteralPath $KeyPath -Name 'Layout File' -Value 'KBDUS.DLL' -PropertyType String -Force | Out-Null
New-ItemProperty -LiteralPath $KeyPath -Name 'IME File'   -Value $ImeFile   -PropertyType String -Force | Out-Null
Write-Host "[ime32] wrote keyboard layout key $Klid"

# -- 4. Add it to the current user's keyboard list ---------------------
$ok = [FeiheImeInput]::InstallLayoutOrTip("0804:$Klid", 0)
if ($ok) { Write-Host "[ime32] InstallLayoutOrTip($Klid, 0) => OK" }
else {
    $err = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
    Write-Host "[ime32] InstallLayoutOrTip($Klid) failed, err=$err" -ForegroundColor Yellow
}

# -- 5. Restart ctfmon so the input tip is reloaded --------------------
Get-Process ctfmon -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Write-Host "[ime32] done. Pick the layout named '$LayoutName' next to the TSF entry."
exit 0
