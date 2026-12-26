// Narrow this test's own token. Windows must grant the requested access
// both to the ordinary caller and to the single restricting SID.
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Security.Principal;
using Microsoft.Win32.SafeHandles;

public static class LayerRestrictedAccess {
    [StructLayout(LayoutKind.Sequential)]
    struct SidAndAttributes { public IntPtr Sid; public uint Attributes; }

    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool CreateRestrictedToken(SafeAccessTokenHandle token, uint flags,
        uint disabled, IntPtr disable, uint deleted, IntPtr delete,
        uint count, ref SidAndAttributes restrict, out SafeAccessTokenHandle result);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern SafeFileHandle CreateFileW(string name, uint access, uint sharing,
        IntPtr security, uint disposition, uint flags, IntPtr template);

    public static int Open(string path, SecurityIdentifier restriction, bool write) {
        var bytes = new byte[restriction.BinaryLength];
        restriction.GetBinaryForm(bytes, 0);
        var pin = GCHandle.Alloc(bytes, GCHandleType.Pinned);
        try {
            var limit = new SidAndAttributes { Sid = pin.AddrOfPinnedObject() };
            using var user = WindowsIdentity.GetCurrent();
            if (!CreateRestrictedToken(user.AccessToken, 1, 0, IntPtr.Zero, 0, IntPtr.Zero,
                1, ref limit, out var token)) throw new Win32Exception(Marshal.GetLastWin32Error());
            using (token) {
                return WindowsIdentity.RunImpersonated(token, () => {
                    using var file = CreateFileW(path, write ? 2u : 1u, 7, IntPtr.Zero,
                        3, 0x80, IntPtr.Zero);
                    return file.IsInvalid ? Marshal.GetLastWin32Error() : 0;
                });
            }
        } finally { pin.Free(); }
    }
}
