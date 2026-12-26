// Single requests for the Q and X cases. See measurement-append.md.
// This helper runs in the test process only.
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public static class AppendWorkload {
    [StructLayout(LayoutKind.Sequential)]
    public struct Io {
        public ulong Reads, Writes, Other, ReadBytes, WrittenBytes, OtherBytes;
    }
    [DllImport("kernel32.dll",SetLastError=true)]
    static extern bool GetProcessIoCounters(IntPtr process, out Io io);
    public static string Counters(System.Diagnostics.Process process) {
        Io io;
        process.Refresh();
        if(!GetProcessIoCounters(process.Handle,out io))
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        return String.Format("cpu={0} threads={1} ws={2} peak={3} private={4} reads={5} writes={6} readBytes={7} writtenBytes={8}",
             process.TotalProcessorTime.Ticks*100, process.Threads.Count,
             process.WorkingSet64,process.PeakWorkingSet64,process.PrivateMemorySize64,
             io.Reads,io.Writes,io.ReadBytes,io.WrittenBytes);
    }

    const string Changed = @"d07\f123.bin";
    const int At = 131073;
    const uint AppendData = 4, GenericWrite = 0x40000000;
    const uint OpenExisting = 3;
    const int FileStandardInfo = 1;

    [StructLayout(LayoutKind.Sequential)]
    struct StandardInfo {
        public long AllocationSize, EndOfFile;
        public uint NumberOfLinks;
        public byte DeletePending, Directory;
    }
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern SafeFileHandle CreateFileW(string path, uint access, FileShare sharing,
        IntPtr security, uint creation, uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool GetFileInformationByHandleEx(SafeFileHandle handle, int kind,
        out StandardInfo info, uint size);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool WriteFile(SafeFileHandle handle, byte[] data, uint size,
        out uint written, IntPtr overlapped);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool SetFilePointerEx(SafeFileHandle handle, long offset,
        out long position, uint origin);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool DeviceIoControl(SafeFileHandle file, uint code, ref long vcn, int inputSize,
        [Out] byte[] buffer, int size, out int bytes, IntPtr overlapped);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool GetDiskFreeSpaceW(string root, out uint sectorsPerCluster,
        out uint bytesPerSector, out uint free, out uint total);

    static long ExtentBytes(SafeFileHandle file, StandardInfo info, long cluster, byte[] map) {
        // FSCTL_GET_RETRIEVAL_POINTERS. Resident data has no extra clusters.
        long from = 0;
        int bytes;
        if (!DeviceIoControl(file, 0x90073, ref from, 8, map, map.Length, out bytes, IntPtr.Zero)) {
            int error = Marshal.GetLastWin32Error();
            if (error == 38 && info.EndOfFile < cluster) return 0; // ERROR_HANDLE_EOF
            throw new Win32Exception(error);
        }
        int count = BitConverter.ToInt32(map, 0);
        if (count <= 0 || bytes != checked(16 + 16 * count) || BitConverter.ToInt64(map, 8) != 0)
            throw new IOException("incomplete extent map");
        long next = 0;
        for (int i = 0; i < count; ++i) {
            long end = BitConverter.ToInt64(map, 16 + i * 16);
            long lcn = BitConverter.ToInt64(map, 24 + i * 16);
            if (lcn < 0 || end <= next) throw new IOException("unexpected sparse or invalid extent");
            next = end;
        }
        long size = checked(next * cluster);
        if (size != info.AllocationSize || size < info.EndOfFile)
            throw new IOException("extent and allocation size differ");
        return size;
    }

    static SafeFileHandle Open(string path, uint access) {
        var file = CreateFileW(path, access, FileShare.ReadWrite | FileShare.Delete,
            IntPtr.Zero, OpenExisting, 0, IntPtr.Zero);
        if (file.IsInvalid) {
            int error = Marshal.GetLastWin32Error();
            file.Dispose();
            throw new Win32Exception(error, "opening " + path);
        }
        return file;
    }
    public static long Allocation(string directory, string pattern) {
        uint sectors, bytes, free, clusters;
        if (!GetDiskFreeSpaceW(Path.GetPathRoot(directory), out sectors, out bytes, out free, out clusters))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        long cluster = checked((long)sectors * bytes);
        byte[] map = new byte[524288];
        long total = 0;
        foreach (string path in Directory.GetFiles(directory, pattern, SearchOption.AllDirectories)) {
            using (var file = Open(path, 0)) {
                StandardInfo info;
                if (!GetFileInformationByHandleEx(file, FileStandardInfo, out info,
                        (uint)Marshal.SizeOf(typeof(StandardInfo))))
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                if (info.NumberOfLinks != 1 || info.Directory != 0 || info.AllocationSize < 0)
                    throw new IOException("ambiguous allocation for " + path);
                total = checked(total + ExtentBytes(file, info, cluster, map));
            }
        }
        return total;
    }
    static byte[] Bytes(int count, int bias) {
        byte[] data = new byte[count];
        for (int i = 0; i < count; ++i) data[i] = (byte)((i + bias) % 251);
        return data;
    }
    public static byte[] AppendBytes() { return Bytes(786439, 13); }
    public static byte[] OverwriteBytes() { return Bytes(524349, 113); }
    static void Send(SafeFileHandle handle, byte[] data) {
        uint written;
        if (!WriteFile(handle, data, (uint)data.Length, out written, IntPtr.Zero))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        if (written != data.Length) throw new IOException("short write " + written);
    }
    public static void Write(string root, byte[] append, byte[] overwrite) {
        string path = Path.Combine(root, Changed);
        using (var file = Open(path, AppendData)) Send(file, append);
        using (var file = Open(path, GenericWrite)) {
            long position;
            if (!SetFilePointerEx(file, At, out position, 0))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            if (position != At) throw new IOException("wrong offset");
            Send(file, overwrite);
        }
    }
    public static void Verify(string root, bool modified) {
        byte[] actual = File.ReadAllBytes(Path.Combine(root, Changed));
        if (actual.Length != (modified ? 790535 : 4096)) throw new IOException("wrong length");
        for (int i = 0; i < actual.Length; ++i) {
            byte expected = i < 4096 ? (byte)"07/123/"[i % 7] :
                (i >= At && i < At + 524349 ? (byte)((i - At + 113) % 251) :
                    (byte)((i - 4096 + 13) % 251));
            if (actual[i] != expected) throw new IOException("unexpected byte at " + i);
        }
    }
}
