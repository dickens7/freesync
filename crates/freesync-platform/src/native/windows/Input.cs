
public static class FreeSyncHandler {
    const ulong INPUT_MARKER = 0x46535943;
    const ulong PASTE_MARKER = 0x46535056;
    [StructLayout(LayoutKind.Sequential)] struct POINT { public int X; public int Y; }
    [StructLayout(LayoutKind.Sequential)] struct RECT { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)] struct MONITORINFO { public uint Size; public RECT Monitor, Work; public uint Flags; }
    [StructLayout(LayoutKind.Sequential)] struct KEYBDINPUT {
        public ushort wVk; public ushort wScan; public uint dwFlags; public uint time; public UIntPtr dwExtraInfo;
    }
    [StructLayout(LayoutKind.Sequential)] struct MOUSEINPUT {
        public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public UIntPtr dwExtraInfo;
    }
    [StructLayout(LayoutKind.Explicit)] struct INPUTUNION {
        [FieldOffset(0)] public KEYBDINPUT ki;
        [FieldOffset(0)] public MOUSEINPUT mi;
    }
    [StructLayout(LayoutKind.Sequential)] struct INPUT { public uint type; public INPUTUNION U; }
    [DllImport("user32.dll", SetLastError=true)] static extern uint SendInput(uint count, INPUT[] inputs, int size);
    [DllImport("user32.dll", SetLastError=true)] static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll", SetLastError=true)] static extern bool GetCursorPos(out POINT point);
    [DllImport("user32.dll")] static extern short GetAsyncKeyState(int key);
    [DllImport("user32.dll")] static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] static extern IntPtr MonitorFromPoint(POINT point, uint flags);
    [DllImport("user32.dll", SetLastError=true)] static extern bool GetMonitorInfo(IntPtr monitor, ref MONITORINFO info);

    static FreeSyncHandler() {
        // Cursor and monitor geometry must share native desktop coordinates.
        // PowerShell may already have initialized its process DPI context.
        try {
            if (SetThreadDpiAwarenessContext(new IntPtr(-4)) != IntPtr.Zero) return;
        } catch (EntryPointNotFoundException) {}
        SetProcessDPIAware();
    }

    static INPUT Key(ushort vk, bool down, ulong marker) {
        INPUT input = new INPUT();
        input.type = 1;
        input.U.ki.wVk = vk;
        bool extended = (vk >= 0x21 && vk <= 0x28) || vk == 0x2D || vk == 0x2E ||
                        vk == 0x5B || vk == 0x5C || vk == 0xA3 || vk == 0xA5;
        input.U.ki.dwFlags = (down ? 0u : 2u) | (extended ? 1u : 0u);
        input.U.ki.dwExtraInfo = new UIntPtr(marker);
        return input;
    }

    static void Send(params INPUT[] inputs) {
        uint sent = SendInput((uint)inputs.Length, inputs, Marshal.SizeOf(typeof(INPUT)));
        if (sent != inputs.Length) {
            int error = Marshal.GetLastWin32Error();
            throw new InvalidOperationException("SendInput inserted " + sent + "/" + inputs.Length +
                " events (Win32 " + error + "). Check the active desktop and target integrity level.");
        }
    }

    static INPUT Scroll(int delta, bool horizontal) {
        INPUT input = new INPUT();
        input.U.mi.dwFlags = horizontal ? 0x1000u : 0x0800u;
        input.U.mi.mouseData = unchecked((uint)delta);
        input.U.mi.dwExtraInfo = new UIntPtr(INPUT_MARKER);
        return input;
    }

    static void Paste() {
        // A physical Ctrl may still be held while the clipboard is being materialized.
        INPUT vDown = Key(0x56, true, PASTE_MARKER);
        INPUT vUp = Key(0x56, false, PASTE_MARKER);
        if ((GetAsyncKeyState(0x11) & 0x8000) != 0) {
            Send(vDown, vUp);
        } else {
            Send(Key(0x11, true, PASTE_MARKER), vDown, vUp, Key(0x11, false, PASTE_MARKER));
        }
    }

    public static string Execute(string request) {
        string[] parts = request.Split(' ');
        switch (parts[0]) {
            case "context":
                return FreeSyncDesktop.Context().ToString();
            case "can-handoff":
                // Leave a modifier's key-up and any active mouse drag on the desktop
                // that received its down event.
                if (GetAsyncKeyState(0x01) < 0 || GetAsyncKeyState(0x02) < 0 ||
                    GetAsyncKeyState(0x04) < 0 || GetAsyncKeyState(0x10) < 0 ||
                    GetAsyncKeyState(0x11) < 0 || GetAsyncKeyState(0x12) < 0 ||
                    GetAsyncKeyState(0x5b) < 0 || GetAsyncKeyState(0x5c) < 0) return "0";
                return "1";
            case "paste-target":
                return FreeSyncDesktop.PasteTarget().ToString();
            case "key":
                Send(Key(ushort.Parse(parts[1]), parts[2] == "1", INPUT_MARKER));
                break;
            case "move":
                if (!SetCursorPos(int.Parse(parts[1]), int.Parse(parts[2])))
                    throw new InvalidOperationException("SetCursorPos failed: " + Marshal.GetLastWin32Error());
                break;
            case "button":
                INPUT input = new INPUT();
                input.U.mi.dwFlags = uint.Parse(parts[1]);
                input.U.mi.mouseData = uint.Parse(parts[2]);
                input.U.mi.dwExtraInfo = new UIntPtr(INPUT_MARKER);
                Send(input);
                break;
            case "scroll":
                int horizontal = int.Parse(parts[1]);
                int vertical = int.Parse(parts[2]);
                if (horizontal != 0) Send(Scroll(horizontal, true));
                if (vertical != 0) Send(Scroll(vertical, false));
                break;
            case "cursor":
                POINT point;
                if (!GetCursorPos(out point))
                    throw new InvalidOperationException("GetCursorPos failed: " + Marshal.GetLastWin32Error());
                return point.X + "," + point.Y;
            case "screen":
                MONITORINFO display = new MONITORINFO();
                display.Size = (uint)Marshal.SizeOf(typeof(MONITORINFO));
                if (!GetMonitorInfo(MonitorFromPoint(new POINT(), 1), ref display))
                    throw new InvalidOperationException("GetMonitorInfo failed: " + Marshal.GetLastWin32Error());
                int width = display.Monitor.Right - display.Monitor.Left;
                int height = display.Monitor.Bottom - display.Monitor.Top;
                if (width <= 0 || height <= 0) throw new InvalidOperationException("No active Windows display");
                return display.Monitor.Left + "," + display.Monitor.Top + "," + width + "," + height;
            case "paste":
                Paste();
                break;
            default:
                throw new ArgumentException("Unknown input operation");
        }
        return "";
    }
}
