using System;
using System.Runtime.InteropServices;
public static class Native {
  [StructLayout(LayoutKind.Sequential)]
  public struct FT {
    public uint Low, High;
  }
  [StructLayout(LayoutKind.Sequential)]
  public struct ThreadEntry {
    public uint Exit;
    public IntPtr Teb;
    public uint Pid, Tid;
    public UIntPtr Affinity;
    public int Priority, BasePriority;
    public IntPtr Reserved1;
    public ushort Reserved2;
    public FT Create, ExitTime, Kernel, User;
    public IntPtr Start;
    public FT Capture;
    public int Flags;
    public ushort Suspend, Size;
    public IntPtr Context;
  }
  [DllImport("kernel32", SetLastError = true)]
  public static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
  [DllImport("kernel32", SetLastError = true)]
  public static extern IntPtr OpenThread(uint access, bool inherit, uint tid);
  [DllImport("kernel32", SetLastError = true)]
  public static extern bool CloseHandle(IntPtr h);
  [DllImport("kernel32")]
  public static extern IntPtr GetCurrentProcess();
  [DllImport("kernel32", CharSet = CharSet.Unicode)]
  public static extern IntPtr GetModuleHandle(string name);
  [DllImport("kernel32", CharSet = CharSet.Ansi)]
  public static extern IntPtr GetProcAddress(IntPtr module, string name);
  [DllImport("kernel32", SetLastError = true)]
  public static extern bool ReadProcessMemory(IntPtr p, IntPtr at, byte[] buf,
                                              UIntPtr len, out UIntPtr read);
  [DllImport("kernel32")]
  public static extern uint PssCaptureSnapshot(IntPtr p, uint flags,
                                               uint context, out IntPtr snap);
  [DllImport("kernel32")]
  public static extern uint PssWalkMarkerCreate(IntPtr allocator,
                                                out IntPtr marker);
  [DllImport("kernel32")]
  public static extern uint PssWalkSnapshot(IntPtr snap, int cls, IntPtr marker,
                                            out ThreadEntry entry, uint size);
  [DllImport("kernel32")]
  public static extern uint PssWalkMarkerFree(IntPtr marker);
  [DllImport("kernel32")]
  public static extern uint PssFreeSnapshot(IntPtr process, IntPtr snap);
  [DllImport("kernel32", SetLastError = true)]
  public static extern bool GetThreadIOPendingFlag(IntPtr t, out bool pending);
  [DllImport("kernel32", SetLastError = true)]
  public static extern bool DuplicateHandle(IntPtr src, IntPtr value,
                                            IntPtr dst, out IntPtr dup,
                                            uint access, bool inherit,
                                            uint options);
  [DllImport("kernel32", SetLastError = true)]
  public static extern bool
  GetFileInformationByHandleEx(IntPtr h, int cls, byte[] data, uint size);
  public static string Capture(IntPtr process, uint tid) {
    IntPtr snap = IntPtr.Zero, marker = IntPtr.Zero;
    uint e = PssCaptureSnapshot(process, 0x180, 0x100003, out snap);
    if (e != 0)
      throw new Exception("PssCaptureSnapshot=" + e);
    try {
      e = PssWalkMarkerCreate(IntPtr.Zero, out marker);
      if (e != 0)
        throw new Exception("PssWalkMarkerCreate=" + e);
      try {
        ThreadEntry ent;
        while ((e = PssWalkSnapshot(
                    snap, 3, marker, out ent,
                    (uint)Marshal.SizeOf(typeof(ThreadEntry)))) == 0) {
          if (ent.Tid == tid) {
            if (ent.Context == IntPtr.Zero || ent.Size < 256)
              throw new Exception("missing CONTEXT size=" + ent.Size);
            return String.Format("tid={0} context_size={1} rip={2:x} r10={3:x}",
                                 ent.Tid, ent.Size,
                                 Marshal.ReadInt64(ent.Context, 248),
                                 Marshal.ReadInt64(ent.Context, 200));
          }
        }
        throw new Exception("PssWalkSnapshot code=" + e + " tid not found");
      } finally {
        Console.WriteLine("PssWalkMarkerFree=" + PssWalkMarkerFree(marker));
      }
    } finally {
      Console.WriteLine("PssFreeSnapshot=" +
                        PssFreeSnapshot(GetCurrentProcess(), snap));
    }
  }
}
