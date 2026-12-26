using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public static class LayerOverwriteProbe
{
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern SafeFileHandle CreateFileW(string path, uint access, uint share,
        IntPtr security, uint disposition, uint attributes, IntPtr template);

    public static void Overwrite(string path, uint attributes)
    {
        // GENERIC_WRITE, all sharing, CREATE_ALWAYS
        using (var file = CreateFileW(path, 0x40000000, 7, IntPtr.Zero, 2, attributes, IntPtr.Zero))
        {
            if (file.IsInvalid)
                throw new Win32Exception(Marshal.GetLastWin32Error());
        }
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct UnicodeString
    {
        public ushort Length, MaximumLength;
        public IntPtr Buffer;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct ObjectAttributes
    {
        public uint Length;
        public IntPtr RootDirectory, ObjectName;
        public uint Attributes;
        public IntPtr SecurityDescriptor, SecurityQualityOfService;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct IoStatus
    {
        public IntPtr Status, Information;
    }

    [DllImport("ntdll.dll")]
    private static extern int NtCreateFile(out SafeFileHandle file, uint access,
        ref ObjectAttributes name, out IoStatus result, IntPtr allocation,
        uint attributes, uint share, uint disposition, uint options, IntPtr ea, uint eaSize);

    // Win32 CREATE_ALWAYS merges attributes. FILE_SUPERSEDE requests replacement.
    public static void Supersede(string path, uint attributes)
    {
        string name = @"\??\" + Path.GetFullPath(path);
        var text = new UnicodeString {
            Length = checked((ushort)(name.Length * 2)),
            MaximumLength = checked((ushort)((name.Length + 1) * 2)),
            Buffer = Marshal.StringToHGlobalUni(name)
        };
        try
        {
            var obj = new ObjectAttributes {
                Length = (uint)Marshal.SizeOf<ObjectAttributes>(),
                ObjectName = Marshal.AllocHGlobal(Marshal.SizeOf<UnicodeString>()),
                Attributes = 0x40 // OBJ_CASE_INSENSITIVE
            };
            try
            {
                Marshal.StructureToPtr(text, obj.ObjectName, false);
                // GENERIC_WRITE | DELETE | SYNCHRONIZE, FILE_SUPERSEDE,
                // FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT
                int status = NtCreateFile(out var file, 0x40110000, ref obj, out var result,
                    IntPtr.Zero, attributes, 7, 0, 0x60, IntPtr.Zero, 0);
                using (file)
                {
                    if (status != 0 || result.Information != IntPtr.Zero)
                        throw new IOException($"FILE_SUPERSEDE: status 0x{status:x8}, information {result.Information}");
                }
            }
            finally { Marshal.FreeHGlobal(obj.ObjectName); }
        }
        finally { Marshal.FreeHGlobal(text.Buffer); }
    }
}
