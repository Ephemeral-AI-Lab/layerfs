using System;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public static class NameChange {
    // Windows x64. The modifying handle requests DELETE and shares all access.
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern SafeFileHandle CreateFileW(string path, uint access, uint share,
        IntPtr sa, uint disposition, uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool SetFileInformationByHandle(SafeFileHandle h, int kind,
        byte[] info, uint size);

    public static int Apply(string path, string target) {
        using (var h = CreateFileW(path, 0x10000, 7, IntPtr.Zero, 3, 0, IntPtr.Zero)) {
            if (h.IsInvalid) return Marshal.GetLastWin32Error();
            var remove = String.IsNullOrEmpty(target);
            var info = new byte[remove ? 4 : 24 + target.Length * 2];
            // DELETE or REPLACE_IF_EXISTS, with POSIX_SEMANTICS in either case.
            info[0] = 3;
            if (!remove) {
                var name = System.Text.Encoding.Unicode.GetBytes(target);
                BitConverter.GetBytes(name.Length).CopyTo(info, 16);
                name.CopyTo(info, 20);
            }
            // FileDispositionInfoEx and FileRenameInfoEx.
            return SetFileInformationByHandle(h, remove ? 21 : 22, info,
                (uint)info.Length) ? 0 : Marshal.GetLastWin32Error();
        }
    }
}
