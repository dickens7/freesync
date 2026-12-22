// Shared by the two STA helpers. Use .NET Framework / C# 5 syntax for Windows PowerShell 5.1.
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Globalization;

public static class FreeSyncWorker {
    static readonly UTF8Encoding Utf8 = new UTF8Encoding(false, false);

    // A little-endian byte count followed by raw UTF-8, independent of the console code page.
    static void Reply(BinaryWriter output, string value) {
        byte[] bytes = Utf8.GetBytes(value);
        output.Write(bytes.Length);
        output.Write(bytes);
        output.Flush();
    }

    public static void Run() {
        System.Threading.Thread.CurrentThread.CurrentCulture = CultureInfo.InvariantCulture;
        using (var input = new BinaryReader(Console.OpenStandardInput()))
        using (var output = new BinaryWriter(Console.OpenStandardOutput())) {
            Reply(output, "ready");
            while (true) {
                int count;
                try { count = input.ReadInt32(); }
                catch (EndOfStreamException) { return; } // Daemon exited.
                byte[] request = input.ReadBytes(count);
                if (request.Length != count) return;
                try {
                    string response = FreeSyncHandler.Execute(Utf8.GetString(request));
                    Reply(output, "=" + response);
                } catch (Exception ex) {
                    Reply(output, "!" + ex.Message);
                }
            }
        }
    }
}
