// The made-up program of test.ps1. It has a window and a mutex like Cloud Sync, and takes 1.5 s to end when it is asked
// to quit. With "deaf.txt" beside it, it does not answer.
using System; using System.IO; using System.Runtime.InteropServices; using System.Threading;
static class App {
  delegate IntPtr Proc(IntPtr h, uint m, IntPtr w, IntPtr l);
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  struct Class { public uint style; public Proc proc; public int a, b; public IntPtr inst, icon, cursor, back; public string menu, name; }
  [StructLayout(LayoutKind.Sequential)] struct Msg { public IntPtr h; public uint m; public IntPtr w, l; public uint t; public int x, y; }
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern ushort RegisterClassW(ref Class c);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr CreateWindowExW(uint ex, string cls, string t, uint s, int x, int y, int w, int h, IntPtr p, IntPtr m, IntPtr i, IntPtr l);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr DefWindowProcW(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] static extern int GetMessageW(out Msg m, IntPtr h, uint a, uint b);
  [DllImport("user32.dll")] static extern IntPtr DispatchMessageW(ref Msg m);
  [DllImport("user32.dll")] static extern void PostQuitMessage(int c);
  static void Main() {
    string exe = System.Reflection.Assembly.GetExecutingAssembly().Location, name = Path.GetFileNameWithoutExtension(exe), dir = Path.GetDirectoryName(exe);
    bool first; var mutex = new Mutex(true, "Local\\" + name + "SingleInstance", out first);
    if (!first) return;
    bool deaf = File.Exists(Path.Combine(dir, "deaf.txt"));
    Proc proc = (h, m, w, l) => { if (m == 0x8002 && !deaf) { PostQuitMessage(0); return IntPtr.Zero; } return DefWindowProcW(h, m, w, l); };
    var c = new Class { proc = proc, name = name + "Tray" };
    RegisterClassW(ref c);
    CreateWindowExW(0, c.name, name, 0, 0, 0, 0, 0, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
    new Thread(() => { Thread.Sleep(90000); Environment.Exit(0); }) { IsBackground = true }.Start(); // (never left behind)
    File.AppendAllText(Path.Combine(dir, "started.txt"), "x");
    Msg msg; while (GetMessageW(out msg, IntPtr.Zero, 0, 0) > 0) DispatchMessageW(ref msg);
    Thread.Sleep(1500);
    File.WriteAllText(Path.Combine(dir, "saved.txt"), "saved");
    GC.KeepAlive(mutex); GC.KeepAlive(proc);
  }
}
