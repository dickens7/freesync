
public static class FreeSyncHandler {
    [DllImport("user32.dll")] static extern uint GetClipboardSequenceNumber();
    static T WithClipboardRetry<T>(Func<T> action) {
        for (int attempt = 0; attempt < 5; attempt++) {
            try { return action(); }
            catch (ExternalException) {
                if (attempt == 4) throw;
                System.Threading.Thread.Sleep(20 * (attempt + 1));
            }
        }
        return action();
    }
    public static string Execute(string request) {
        string argument = request.Substring(1);
        switch (request[0]) {
            case 'S': return GetClipboardSequenceNumber().ToString();
            case 'R':
                return WithClipboardRetry(() => {
                    var data = System.Windows.Forms.Clipboard.GetDataObject();
                    if (data == null) return "";
                    if (data.GetDataPresent(System.Windows.Forms.DataFormats.FileDrop)) {
                        var files = data.GetData(System.Windows.Forms.DataFormats.FileDrop) as string[];
                        if (files != null && files.Length != 0) return "F" + String.Join("\0", files);
                    }
                    if (data.GetDataPresent(System.Windows.Forms.DataFormats.Bitmap)) {
                        using (var image = data.GetData(System.Windows.Forms.DataFormats.Bitmap) as System.Drawing.Image) {
                            if (image != null) {
                                image.Save(argument, System.Drawing.Imaging.ImageFormat.Png);
                                return "I";
                            }
                        }
                    }
                    string text = data.GetData(System.Windows.Forms.DataFormats.UnicodeText) as string;
                    return String.IsNullOrEmpty(text) ? "" : "T" + text;
                });
            case 'T':
                WithClipboardRetry(() => {
                    if (String.IsNullOrEmpty(argument)) System.Windows.Forms.Clipboard.Clear();
                    else System.Windows.Forms.Clipboard.SetText(argument);
                    return 0;
                });
                break;
            case 'F':
                WithClipboardRetry(() => {
                    var paths = new System.Collections.Specialized.StringCollection();
                    paths.AddRange(argument.Split('\0'));
                    System.Windows.Forms.Clipboard.SetFileDropList(paths);
                    return 0;
                });
                break;
            case 'I':
                WithClipboardRetry(() => {
                    using (var image = System.Drawing.Image.FromFile(argument)) {
                        System.Windows.Forms.Clipboard.SetImage(image);
                    }
                    return 0;
                });
                break;
            default:
                throw new ArgumentException("Unknown clipboard operation");
        }
        return "";
    }
}
