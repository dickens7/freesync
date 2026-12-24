using System;
using System.Runtime.InteropServices;
using System.Threading;

// Shared-desktop input only while the daemon has selected a single paired
// display. Disabled events pass through without inspecting the key or button.
public static class FreeSyncHandoff {
    [StructLayout(LayoutKind.Sequential)]
    struct MSG { public IntPtr window; public uint msg; public UIntPtr wp; public IntPtr lp; public uint time; public int x,y; public uint extra; }
    [StructLayout(LayoutKind.Sequential)]
    struct Key { public uint vk,scan,flags,time; public UIntPtr tag; }
    [StructLayout(LayoutKind.Sequential)]
    struct Mouse { public int x,y; public uint data,flags,time; public UIntPtr tag; }
    delegate IntPtr Proc(int code,IntPtr w,IntPtr l);
    [DllImport("user32.dll",SetLastError=true)] static extern IntPtr SetWindowsHookEx(int id,Proc callback,IntPtr module,uint thread);
    [DllImport("user32.dll")] static extern bool UnhookWindowsHookEx(IntPtr h);
    [DllImport("user32.dll")] static extern IntPtr CallNextHookEx(IntPtr h,int code,IntPtr w,IntPtr l);
    [DllImport("user32.dll")] static extern int GetMessage(out MSG message,IntPtr window,uint min,uint max);
    [DllImport("user32.dll")] static extern short GetAsyncKeyState(int key);
    [DllImport("kernel32.dll",CharSet=CharSet.Unicode)] static extern IntPtr GetModuleHandle(string name);
    static readonly Proc keyProc=Keyboard, mouseProc=Button;
    static volatile bool active;
    static volatile int modifiers;
    static bool FromPeer(UIntPtr tag) { return tag.ToUInt64()==0x46535943 || tag.ToUInt64()==0x46535056; }
    static bool Supported(uint v) {
        return v==8 || v==9 || v==13 || (v>=16 && v<=18) || v==27 || (v>=32 && v<=40)
            || (v>=48 && v<=57) || (v>=65 && v<=90) || (v>=112 && v<=123)
            || (v>=160 && v<=165) || (v>=186 && v<=192) || (v>=219 && v<=222);
    }
    static IntPtr Forward(uint vk,bool down) {
        Console.WriteLine(vk.ToString()+(down ? " 1" : " 0"));
        Console.Out.Flush();
        return (IntPtr)1;
    }
    static bool IsDown(int vk) { return (GetAsyncKeyState(vk) & 0x8000) != 0; }
    static int ModifierBit(uint vk) {
        switch (vk) {
        case 0x11: case 0xA2: return 1;
        case 0xA3: return 2;
        case 0x12: case 0xA4: return 4;
        case 0xA5: return 8;
        case 0x10: case 0xA0: return 16;
        case 0xA1: return 32;
        default: return 0;
        }
    }
    public static bool ShouldRelease(uint vk, bool ctrl, bool alt, bool shift, bool win) {
        return win || vk == 0x5B || vk == 0x5C ||
            (alt && (vk == 0x09 || vk == 0x73)) ||
            (ctrl && (shift || alt) && vk == 0x1B);
    }
    static bool LocalEscape(uint vk) {
        // End capture before local navigation or the explicit recovery shortcut.
        bool alt = (modifiers & 12) != 0 || IsDown(0x12) || IsDown(0xA4) || IsDown(0xA5);
        bool ctrl = (modifiers & 3) != 0 || IsDown(0x11) || IsDown(0xA2) || IsDown(0xA3);
        bool shift = (modifiers & 48) != 0 || IsDown(0x10) || IsDown(0xA0) || IsDown(0xA1);
        return ShouldRelease(vk, ctrl, alt, shift, IsDown(0x5B) || IsDown(0x5C));
    }
    static IntPtr Keyboard(int code,IntPtr w,IntPtr l) {
        // Never swallow input on a desktop change between daemon polls.
        if (active && code==0 && FreeSyncDesktop.Context()!=0) {
            var k=(Key)Marshal.PtrToStructure(l,typeof(Key));
            if (!FromPeer(k.tag)) {
                bool down=w==(IntPtr)0x100 || w==(IntPtr)0x104;
                int bit=ModifierBit(k.vk);
                modifiers=down ? modifiers | bit : modifiers & ~bit;
                if (down && LocalEscape(k.vk)) {
                    active=false;
                    modifiers=0;
                    Console.WriteLine("released");
                    Console.Out.Flush();
                } else if (Supported(k.vk)) return Forward(k.vk,down);
            }
        }
        return CallNextHookEx(IntPtr.Zero,code,w,l);
    }
    static IntPtr Button(int code,IntPtr w,IntPtr l) {
        if (active && code==0 && w!=(IntPtr)0x200 && FreeSyncDesktop.Context()!=0) {
            var m=(Mouse)Marshal.PtrToStructure(l,typeof(Mouse));
            if (!FromPeer(m.tag)) {
                switch (w.ToInt32()) {
                case 0x20A: case 0x20E:
                    int delta = unchecked((short)(m.data >> 16));
                    Console.WriteLine(w==(IntPtr)0x20A ? "scroll 0 "+delta : "scroll "+delta+" 0");
                    Console.Out.Flush();
                    return (IntPtr)1;
                case 0x201: case 0x202: return Forward(1,w==(IntPtr)0x201);
                case 0x204: case 0x205: return Forward(2,w==(IntPtr)0x204);
                case 0x207: case 0x208: return Forward(4,w==(IntPtr)0x207);
                case 0x20b: case 0x20c: return Forward(4+(m.data>>16),w==(IntPtr)0x20b);
                }
            }
        }
        return CallNextHookEx(IntPtr.Zero,code,w,l);
    }
    public static void Run() {
        var control=new System.Threading.Thread(() => {
            using(var pipe=Console.OpenStandardInput()) {
                int b;
                while ((b=pipe.ReadByte())!=-1) {
                    active=b==1;
                    if (!active) modifiers=0;
                }
            }
            active=false;
            Environment.Exit(0);
        });
        control.IsBackground=true;
        control.Start();
        var mod=GetModuleHandle(null);
        var keyboard=SetWindowsHookEx(13,keyProc,mod,0);
        var mouse=SetWindowsHookEx(14,mouseProc,mod,0);
        try {
            if (keyboard==IntPtr.Zero || mouse==IntPtr.Zero) throw new InvalidOperationException("Desktop handoff hook unavailable");
            Console.WriteLine("ready");
            Console.Out.Flush();
            MSG msg;
            while (GetMessage(out msg,IntPtr.Zero,0,0)>0) {}
        } finally {
            UnhookWindowsHookEx(mouse);
            UnhookWindowsHookEx(keyboard);
        }
    }
}
