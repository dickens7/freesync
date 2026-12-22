using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading;

public static class FreeSyncPasteHook {
    const int WH_KEYBOARD_LL = 13;
    const int WM_KEYDOWN = 0x0100;
    const int WM_KEYUP = 0x0101;
    const int WM_SYSKEYDOWN = 0x0104;
    const int WM_SYSKEYUP = 0x0105;
    const int VK_CONTROL = 0x11;
    const int VK_LCONTROL = 0xA2;
    const int VK_RCONTROL = 0xA3;
    const int VK_V = 0x56;
    // Remote shortcuts are already resolved against their authenticated peer.
    const ulong INPUT_MARKER = 0x46535943;
    const ulong PASTE_MARKER = 0x46535056;

    [StructLayout(LayoutKind.Sequential)]
    struct KBDLLHOOKSTRUCT {
        public uint vkCode;
        public uint scanCode;
        public uint flags;
        public uint time;
        public UIntPtr dwExtraInfo;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct POINT {
        public int X;
        public int Y;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct MSG {
        public IntPtr hwnd;
        public uint message;
        public UIntPtr wParam;
        public IntPtr lParam;
        public uint time;
        public POINT point;
        public uint lPrivate;
    }

    delegate IntPtr HookProc(int code, IntPtr wParam, IntPtr lParam);

    [DllImport("user32.dll", SetLastError = true)]
    static extern IntPtr SetWindowsHookEx(int hookType, HookProc callback, IntPtr module, uint threadId);
    [DllImport("user32.dll", SetLastError = true)]
    static extern bool UnhookWindowsHookEx(IntPtr hook);
    [DllImport("user32.dll")]
    static extern IntPtr CallNextHookEx(IntPtr hook, int code, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")]
    static extern short GetAsyncKeyState(int key);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr GetModuleHandle(string moduleName);
    [DllImport("user32.dll", SetLastError = true)]
    static extern int GetMessage(out MSG message, IntPtr window, uint minFilter, uint maxFilter);

    static readonly HookProc callback = Hook;
    static volatile bool enabled;
    static bool swallowedV;
    static IntPtr hook;

    public static void Run() {
        Thread control = new Thread(() => {
            // A closed pipe means the daemon exited. Never leave a detached hook swallowing V.
            using (Stream input = Console.OpenStandardInput()) {
                int value;
                while ((value = input.ReadByte()) != -1) enabled = value == 1;
            }
            enabled = false;
            Environment.Exit(0);
        });
        control.IsBackground = true;
        control.Start();

        hook = SetWindowsHookEx(WH_KEYBOARD_LL, callback, GetModuleHandle(null), 0);
        if (hook == IntPtr.Zero) {
            throw new InvalidOperationException("SetWindowsHookEx failed: " + Marshal.GetLastWin32Error());
        }
        Console.WriteLine("ready");
        Console.Out.Flush();
        try {
            MSG message;
            while (GetMessage(out message, IntPtr.Zero, 0, 0) > 0) { }
        } finally {
            UnhookWindowsHookEx(hook);
            hook = IntPtr.Zero;
        }
    }

    static IntPtr Hook(int code, IntPtr wParam, IntPtr lParam) {
        if (code >= 0 && (enabled || swallowedV)) {
            KBDLLHOOKSTRUCT info = (KBDLLHOOKSTRUCT)Marshal.PtrToStructure(
                lParam, typeof(KBDLLHOOKSTRUCT));
            if (info.dwExtraInfo.ToUInt64() == PASTE_MARKER || info.dwExtraInfo.ToUInt64() == INPUT_MARKER)
                return CallNextHookEx(hook, code, wParam, lParam);
            if (info.vkCode != VK_V) {
                // Only a new Ctrl key-down ends a previous paste whose V-up was lost.
                // Clearing swallowedV on Ctrl key-up lets V key-repeat leak as literal 'v'.
                bool ctrlDown = wParam == (IntPtr)WM_KEYDOWN || wParam == (IntPtr)WM_SYSKEYDOWN;
                if (ctrlDown && (info.vkCode == VK_CONTROL || info.vkCode == VK_LCONTROL || info.vkCode == VK_RCONTROL))
                    swallowedV = false;
                return CallNextHookEx(hook, code, wParam, lParam);
            }
            if (FreeSyncDesktop.Context() == 0) {
                swallowedV = false;
                return CallNextHookEx(hook, code, wParam, lParam);
            }
            bool down = wParam == (IntPtr)WM_KEYDOWN || wParam == (IntPtr)WM_SYSKEYDOWN;
            bool up = wParam == (IntPtr)WM_KEYUP || wParam == (IntPtr)WM_SYSKEYUP;
            if (down) {
                // A desktop switch can drop key-up events. Sample Ctrl at V instead of
                // trusting a stale latch that could turn ordinary typing into a paste.
                bool control = (GetAsyncKeyState(VK_CONTROL) & 0x8000) != 0
                    || (GetAsyncKeyState(VK_LCONTROL) & 0x8000) != 0
                    || (GetAsyncKeyState(VK_RCONTROL) & 0x8000) != 0;
                // Leave Ctrl+Shift+V and AltGr combinations to the target application.
                if (control && (GetAsyncKeyState(0x10) & 0x8000) == 0
                        && (GetAsyncKeyState(0x12) & 0x8000) == 0) {
                    if (swallowedV) return (IntPtr)1;
                    if (!enabled) return CallNextHookEx(hook, code, wParam, lParam);
                    swallowedV = true;
                    Console.WriteLine("paste");
                    Console.Out.Flush();
                    return (IntPtr)1;
                }
                swallowedV = false;
            }
            if (up && swallowedV) {
                swallowedV = false;
                return (IntPtr)1;
            }
        }
        return CallNextHookEx(hook, code, wParam, lParam);
    }
}
