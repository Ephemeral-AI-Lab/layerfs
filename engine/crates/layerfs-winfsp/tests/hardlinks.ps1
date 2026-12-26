# Compare the same native API on the NTFS fixture and the WinFsp volume.
# Caller has already made a private directory and a new mount.
param([string]$Native, [string]$Mounted)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class LayerLinkProbe {
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool CreateHardLinkW(string link, string existing, IntPtr reserved);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool GetVolumeInformationW(string root, IntPtr label, uint size,
        out uint serial, out uint component, out uint flags, IntPtr fileSystem, uint count);
    public static int Link(string link, string source) {
        return CreateHardLinkW(link,source,IntPtr.Zero) ? 0 : Marshal.GetLastWin32Error();
    }
    public static bool Advertised(string root) {
        uint serial,component,flags;
        if(!GetVolumeInformationW(root, IntPtr.Zero,0,out serial,out component,
            out flags,IntPtr.Zero,0))
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        return (flags & 0x00400000) != 0;
    }
}
'@
foreach ($path in @($Native,$Mounted)) {
    $source = [IO.Path]::Combine($path,'hardlink-probe.txt')
    $target = [IO.Path]::Combine($path,'hardlink-alias.txt')
    $rootPath = [IO.Path]::GetPathRoot($source)
    $supports = [LayerLinkProbe]::Advertised($rootPath)
    $errorCode = -1
    $handle = [IO.File]::Open($source,'CreateNew','Write','None')
    $handle.Dispose()
    try {
        $errorCode = [LayerLinkProbe]::Link($target,$source)
        Write-Host "Hardlink volume=$rootPath advertised=$supports CreateHardLinkW=$errorCode"
        if ($path -eq $Native) {
            if (!$supports -or $errorCode) { throw 'NTFS positive control failed' }
            [IO.File]::WriteAllText($target,'linked')
            if ([IO.File]::ReadAllText($source) -cne 'linked') { throw 'NTFS alias mismatch' }
        } elseif ($supports -or $errorCode -ne 50 -or [IO.File]::Exists($target)) {
            throw 'Unexpected native link behavior, check the driver and adapter'
        }
    } finally {
        if ($errorCode -eq 0) { [IO.File]::Delete($target) }
        [IO.File]::Delete($source)
    }
}
