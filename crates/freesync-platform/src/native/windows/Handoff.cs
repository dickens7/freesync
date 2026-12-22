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
    static bool LocalEscape(uint vk) {
        // Leave Win+*, Alt+Tab, Alt+F4 and Ctrl+Shift+Esc on the local Windows desktop.
        if (IsDown(0x5B) || IsDown(0x5C)) return true;
        bool alt = IsDown(0x12) || IsDown(0xA4) || IsDown(0xA5);
        if (alt && (vk == 0x09 || vk == 0x73)) return true;
        bool ctrl = IsDown(0x11) || IsDown(0xA2) || IsDown(0xA3);
        bool shift = IsDown(0x10) || IsDown(0xA0) || IsDown(0xA1);
        if (ctrl && shift && vk == 0x1B) return true;
        return false;
    }
    static IntPtr Keyboard(int code,IntPtr w,IntPtr l) {
        // Never swallow input on a desktop change between daemon polls.
        if (active && code==0 && FreeSyncDesktop.Context()!=0) {
            var k=(Key)Marshal.PtrToStructure(l,typeof(Key));
            if (!FromPeer(k.tag) && Supported(k.vk) && !LocalEscape(k.vk))
                return Forward(k.vk,w==(IntPtr)0x100 || w==(IntPtr)0x104);
        }
        return CallNextHookEx(IntPtr.Zero,code,w,l);
    }
    static IntPtr Button(int code,IntPtr w,IntPtr l) {
        if (active && code==0 && w!=(IntPtr)0x200 && FreeSyncDesktop.Context()!=0) {
            var m=(Mouse)Marshal.PtrToStructure(l,typeof(Mouse));
            if (!FromPeer(m.tag)) {
                switch (w.ToInt32()) {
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
        var control=new Thread(() => {
            using(var pipe=Console.OpenStandardInput()) {
                int b;
                while ((b=pipe.ReadByte())!=-1) active=b==1;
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
