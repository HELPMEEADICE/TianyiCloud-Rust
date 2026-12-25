#Requires -Version 7.4
# 在交互式 Windows 桌面运行。需要 WinFsp 和一个可用盘符，使用本地模拟云端。
# 观察同一个“此电脑”视图的项目数。Folder.Items() 会重新枚举，无法检测旧窗口里的红叉。
$ErrorActionPreference = 'Stop'
if (!$IsWindows) { throw '需要 Windows' }
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

public static class TianyiDriveView {
    [ComImport, Guid("6D5140C1-7436-11CE-8034-00AA006009FA"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IServiceProvider {
        void QueryService(in Guid service, in Guid iid, [MarshalAs(UnmanagedType.Interface)] out IFolderView view);
    }
    [ComImport, Guid("CDE725B0-CCC9-4519-917E-325D72FAB4CE"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IFolderView {
        void GetCurrentViewMode(out uint mode);
        void SetCurrentViewMode(uint mode);
        void GetFolder(in Guid iid, out IntPtr folder);
        void Item(int i, out IntPtr pidl);
        void ItemCount(uint flags, out int count);
    }
    public static int Count(object document) {
        var id = typeof(IFolderView).GUID;
        ((IServiceProvider)document).QueryService(id, id, out var view);
        view.ItemCount(2, out var count); // SVGIO_ALLVIEW
        return count;
    }
}
"@

function Wait-DriveCount([int]$expected) {
    for ($i = 0; $i -lt 50; $i++) {
        $actual = [TianyiDriveView]::Count($window.Document)
        if ($actual -eq $expected) { return }
        Start-Sleep -Milliseconds 100
    }
    throw "此电脑项目数应为 $expected，实际 $actual"
}

function Invoke-MountCycle([bool]$crash) {
    $proc = [Diagnostics.Process]::new()
    $proc.StartInfo.FileName = $testExe
    $proc.StartInfo.Arguments = 'winfsp_overlapping_opens_survive_close --ignored --nocapture'
    $proc.StartInfo.UseShellExecute = $false
    $proc.StartInfo.CreateNoWindow = $true
    $proc.StartInfo.RedirectStandardInput = $true
    $proc.StartInfo.RedirectStandardError = $true
    $proc.StartInfo.Environment['TIANYI_TEST_HOLD_MOUNT'] = '1'
    $null = $proc.Start()
    $recovered = $false
    try {
        do {
            $line = $proc.StandardError.ReadLineAsync().WaitAsync([timespan]::FromSeconds(20)).GetAwaiter().GetResult()
            if ($null -eq $line) { throw '测试进程提前退出' }
            Write-Host $line
        } until ($line -match '^ready ([A-Z]:)$')
        $drive = $Matches[1]
        Wait-DriveCount ($baseline + 1)
        if ($crash) { $proc.Kill() } else { $proc.StandardInput.WriteLine('go') }
        if (!$proc.WaitForExit(20000)) { throw '卸载超时' }
        if (!$crash -and $proc.ExitCode -ne 0) { throw $proc.StandardError.ReadToEnd() }
        if ($crash) {
            & $purgeExe
            if ($LASTEXITCODE) { throw '启动恢复失败' }
            $recovered = $true
        }
        Wait-DriveCount $baseline
        if ([IO.DriveInfo]::GetDrives().Name -contains "$drive\") { throw "$drive 未卸载" }
    } finally {
        if (!$proc.HasExited) { $proc.Kill(); $proc.WaitForExit() }
        if (!$recovered -and $proc.ExitCode -ne 0) { & $purgeExe }
        $proc.Dispose()
    }
}

$opened = $false
Push-Location "$PSScriptRoot/.."
try {
    $testExe = cargo test -p tianyi-mount --lib --no-run --message-format=json |
        ConvertFrom-Json | Where-Object executable | Select-Object -ExpandProperty executable
    if ($LASTEXITCODE -or !$testExe) { throw '测试编译失败' }
    $purgeExe = cargo build -p tianyi-mount --example netdrive_purge --message-format=json |
        ConvertFrom-Json | Where-Object executable | Select-Object -ExpandProperty executable
    if ($LASTEXITCODE -or !$purgeExe) { throw '恢复工具编译失败' }
    & $purgeExe
    $shell = New-Object -ComObject Shell.Application
    $computer = $shell.NameSpace(17).Self.Path
    $window = $shell.Windows() | Where-Object { $_.Document.Folder.Self.Path -eq $computer } | Select-Object -First 1
    if (!$window) {
        $shell.Open(17)
        Start-Sleep -Seconds 2
        $window = $shell.Windows() | Where-Object { $_.Document.Folder.Self.Path -eq $computer } | Select-Object -First 1
        $opened = $true
    }
    $baseline = [TianyiDriveView]::Count($window.Document)
    Invoke-MountCycle $false
    Invoke-MountCycle $true
    Write-Host '正常卸载、强制结束后恢复均通过'
} finally {
    if ($opened -and $window.Document.Folder.Self.Path -eq $computer) { $window.Quit() }
    Pop-Location
}
