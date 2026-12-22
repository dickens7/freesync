// Compiled into both low-level hooks and the input worker. The process session
// survives an RDP reconnect, so check the physical console again on every use.
internal static class FreeSyncDesktop {
    const int UOI_IO = 6;
    [DllImport("kernel32.dll")] static extern uint GetCurrentProcessId();
    [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
    [DllImport("kernel32.dll")] static extern bool ProcessIdToSessionId(uint pid, out uint session);
    [DllImport("kernel32.dll")] static extern uint WTSGetActiveConsoleSessionId();
    [DllImport("user32.dll")] static extern IntPtr GetThreadDesktop(uint thread);
    [DllImport("user32.dll", ExactSpelling=true)]
    static extern bool GetUserObjectInformationW(IntPtr obj, int index, out int value, uint size, out uint needed);
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern bool IsWindow(IntPtr window);

    static IntPtr InputDesktop() {
        // Borrowed handle. A lock screen or UAC prompt can own input even on the console.
        IntPtr desktop = GetThreadDesktop(GetCurrentThreadId());
        int active;
        uint needed;
        if (desktop == IntPtr.Zero ||
                !GetUserObjectInformationW(desktop, UOI_IO, out active, sizeof(int), out needed) ||
                active == 0) return IntPtr.Zero;
        return desktop;
    }

    internal static ulong ConsoleToken(uint session, uint console, IntPtr desktop) {
        if (session == 0 || console == uint.MaxValue || session != console || desktop == IntPtr.Zero)
            return 0;
        return ((ulong)session << 32) | unchecked((uint)desktop.ToInt64());
    }

    internal static ulong Context() {
        uint session;
        if (!ProcessIdToSessionId(GetCurrentProcessId(), out session)) return 0;
        return ConsoleToken(session, WTSGetActiveConsoleSessionId(), InputDesktop());
    }

    internal static ulong PasteTarget() {
        // Explicit peer input still works in RDP. Only the local hooks require a console.
        if (InputDesktop() == IntPtr.Zero) return 0;
        IntPtr window = GetForegroundWindow();
        return IsWindow(window) ? unchecked((ulong)window.ToInt64()) : 0;
    }
}
