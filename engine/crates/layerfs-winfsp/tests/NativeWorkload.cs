// Test driver shared by the PostgreSQL and SQLite Windows measurements.
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text;

public static class NativeWorkload {
    static byte[] FileBytes(int dir, int file) {
        byte[] seed = Encoding.ASCII.GetBytes(String.Format("{0:D2}/{1:D3}/", dir, file));
        byte[] data = new byte[4096];
        for (int i = 0; i < data.Length; i++) data[i] = seed[i % seed.Length];
        return data;
    }
    public static void Create(string destination) {
        if (Directory.Exists(destination)) throw new IOException("expected absent source");
        for (int d = 0; d < 64; ++d) {
            string dir = Path.Combine(destination, "d" + d.ToString("D2"));
            Directory.CreateDirectory(dir);
            for (int f = 0; f < 256; ++f)
                File.WriteAllBytes(Path.Combine(dir, "f" + f.ToString("D3") + ".bin"), FileBytes(d, f));
        }
    }
    public static byte[] EditBytes() {
        byte[] data = new byte[1048765];
        for (int i = 0; i < data.Length; ++i) data[i] = (byte)(i % 251);
        return data;
    }
    public static void Edit(string root, byte[] bytes) {
        string path = Path.Combine(root, @"d00\change.tmp");
        File.WriteAllBytes(path, bytes);
        File.Move(path, Path.Combine(root, @"d00\saved.bin"));
    }
    public static void Read(string root, bool proof, bool edited) {
        if (Directory.GetDirectories(root).Length != 64) throw new IOException("directory count");
        string[] files = Directory.GetFiles(root, "*", SearchOption.AllDirectories);
        if (files.Length != 16384 + (edited ? 1 : 0)) throw new IOException("file count");
        var names = proof ? new HashSet<string>(files, StringComparer.Ordinal) : null;
        for (int d = 0; d < 64; ++d) {
            string dir = Path.Combine(root, "d" + d.ToString("D2"));
            byte[] data = File.ReadAllBytes(Path.Combine(dir, "f000.bin"));
            if (data.Length != 4096 || (proof && !data.SequenceEqual(FileBytes(d, 0))))
                throw new IOException("probe bytes");
            if (proof) {
                for (int f = 0; f < 256; ++f)
                    if (!names.Remove(Path.Combine(dir, "f" + f.ToString("D3") + ".bin")))
                        throw new IOException("missing fixture name");
            }
        }
        if (!proof) return;
        string saved = Path.Combine(root, @"d00\saved.bin");
        if (edited && (!names.Remove(saved) || !File.ReadAllBytes(saved).SequenceEqual(EditBytes())))
            throw new IOException("saved bytes");
        if (names.Count != 0 || File.Exists(Path.Combine(root, @"d00\change.tmp")) ||
            File.Exists(saved) != edited) throw new IOException("extra path");
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern uint GetCompressedFileSizeW(string path, out uint high);
    public static long Allocated(string directory, string pattern) {
        long total = 0;
        foreach (var path in Directory.GetFiles(directory, pattern, SearchOption.AllDirectories)) {
            uint high;
            uint low = GetCompressedFileSizeW(path, out high);
            if (low == UInt32.MaxValue) throw new Win32Exception(Marshal.GetLastWin32Error());
            total += ((long)high << 32) | low;
        }
        return total;
    }
}
