using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public static class ProbeFile {
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool CreateHardLinkW(string link, string source, IntPtr reserved);
    [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)]
    static extern IntPtr FindFirstFileNameW(string path, uint flags, ref uint length, System.Text.StringBuilder name);
    [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)]
    static extern bool FindNextFileNameW(IntPtr search, ref uint length, System.Text.StringBuilder name);
    [DllImport("kernel32.dll")]
    static extern bool FindClose(IntPtr search);
    public static int Names(string path, out string[] names) {
        var found=new System.Collections.Generic.List<string>();
        names=Array.Empty<string>();
        uint length=4096;
        var name=new System.Text.StringBuilder((int)length);
        var search=FindFirstFileNameW(path,0,ref length,name);
        if(search==new IntPtr(-1)) return Marshal.GetLastWin32Error();
        try {
            do {
                found.Add(name.ToString());
                length=4096;
                name.Clear();
            } while(FindNextFileNameW(search,ref length,name));
            int error=Marshal.GetLastWin32Error();
            names=found.ToArray();
            return error==38 ? 0 : error;
        } finally { FindClose(search); }
    }
    public static int Link(string link, string source) {
        return CreateHardLinkW(link,source,IntPtr.Zero) ? 0 : Marshal.GetLastWin32Error();
    }
    [StructLayout(LayoutKind.Sequential)]
    public struct Information {
        public uint Attributes;
        public System.Runtime.InteropServices.ComTypes.FILETIME Created,Accessed,Written;
        public uint Volume, SizeHigh,SizeLow,Links,IndexHigh,IndexLow;
        public ulong Id => ((ulong)IndexHigh<<32)|IndexLow;
    }
    [DllImport("kernel32.dll",SetLastError=true)]
    static extern bool GetFileInformationByHandle(SafeFileHandle file, out Information info);
    [StructLayout(LayoutKind.Sequential)]
    struct Standard {
        public long Allocated, End;
        public uint Links;
        public byte Deleted, Directory;
    }
    [DllImport("kernel32.dll",SetLastError=true)]
    static extern bool GetFileInformationByHandleEx(SafeFileHandle f, int kind, out Standard info, int size);
    public static uint StandardLinks(string path) {
        using var f=System.IO.File.OpenHandle(path,System.IO.FileMode.Open,System.IO.FileAccess.Read,
            System.IO.FileShare.ReadWrite|System.IO.FileShare.Delete);
        if(!GetFileInformationByHandleEx(f,1,out var info,Marshal.SizeOf<Standard>())) throw new Win32Exception();
        return info.Links;
    }
    // Exercise the native information classes as a control for redirector
    // behavior. Keep unsupported results separate from observed link counts.
    [StructLayout(LayoutKind.Sequential)]
    struct IoStatus { public IntPtr Status, Information; }
    [DllImport("ntdll.dll")]
    static extern uint NtQueryInformationFile(SafeFileHandle file, out IoStatus status,
        [Out] byte[] buffer, int length, int kind);
    public static string NativeInfo(string path) {
        using var file=System.IO.File.OpenHandle(path,System.IO.FileMode.Open,System.IO.FileAccess.Read,
            System.IO.FileShare.ReadWrite|System.IO.FileShare.Delete);
        var fields=new System.Collections.Generic.List<string>();
        foreach (int kind in new[] {5,18,46,54,62}) {
            var buffer=new byte[65536];
            uint status=NtQueryInformationFile(file,out var io,buffer,buffer.Length,kind);
            if(status!=0) {
                fields.Add(kind+"=NTSTATUS-"+status.ToString("X8"));
                continue;
            }
            // FILE_STANDARD_INFORMATION, FILE_ALL_INFORMATION, FILE_LINKS_INFORMATION,
            // FILE_STANDARD_LINK_INFORMATION, FILE_LINKS_FULL_ID_INFORMATION.
            int offset=kind==5 ? 16 : kind==18 ? 56 : 4;
            if(io.Information.ToInt64()<offset+4) throw new InvalidOperationException("Short native reply");
            fields.Add(kind+"="+BitConverter.ToUInt32(buffer,offset));
        }
        return string.Join(" ",fields);
    }
    public static Information Query(string path) {
        using var f=System.IO.File.OpenHandle(path,System.IO.FileMode.Open,System.IO.FileAccess.Read,
            System.IO.FileShare.ReadWrite|System.IO.FileShare.Delete);
        if(!GetFileInformationByHandle(f,out var info)) throw new Win32Exception();
        return info;
    }
}
