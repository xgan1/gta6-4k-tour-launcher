using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Text;
using System.Text.RegularExpressions;
using System.Windows;
using System.Windows.Controls;

internal static class LauncherBindings
{
    static readonly string[,] Fields = {
        {"MoveUp","向前"},{"MoveDown","向后"},{"MoveLeft","向左"},{"MoveRight","向右"},
        {"RT","RT · 油门 / 射击"},{"LT","LT · 刹车 / 瞄准"},{"A","A · 确认"},{"B","B · 返回"},
        {"X","X"},{"Y","Y · 上下车"},{"LB","LB · 左肩键"},{"RB","RB · 右肩键"},
        {"LS","按下左摇杆"},{"RS","按下右摇杆"},{"Menu","菜单"},{"View","视图"},
        {"DpadUp","十字键 ↑"},{"DpadDown","十字键 ↓"},{"DpadLeft","十字键 ←"},{"DpadRight","十字键 →"},
        {"Sensitivity","鼠标灵敏度"}
    };
    static readonly Regex Key = new Regex(@"\A(?:[A-Z0-9]|MOUSE[1-5]|WHEELUP|WHEELDOWN|BACKSPACE|TAB|ENTER|SHIFT|CTRL|ALT|ESC|SPACE|LEFT|UP|RIGHT|DOWN|0X[0-9A-F]{1,2})\z", RegexOptions.IgnoreCase | RegexOptions.CultureInvariant);

    static bool Valid(string name, string value) {
        if (name == "Sensitivity") {
            float n;
            return float.TryParse(value, NumberStyles.Float, CultureInfo.InvariantCulture, out n) && n > 0 && !float.IsInfinity(n);
        }
        foreach (var piece in value.Split(',')) {
            var k = piece.Trim();
            if (!Key.IsMatch(k)) return false;
            if (k.StartsWith("0x", StringComparison.OrdinalIgnoreCase)) {
                int code = Convert.ToInt32(k.Substring(2), 16);
                if (code == 0 || code == 255) return false;
            }
        }
        return true;
    }

    internal static void Edit(Window owner, string folder, string defaults) {
        if (!Directory.Exists(folder)) throw new IOException("请先用这个分支启动一次，再编辑它的键位。");
        string path = Path.Combine(folder, "bindings.ini");
        string original = File.Exists(path) ? File.ReadAllText(path) : null;
        string template = original ?? File.ReadAllText(defaults);
        var dialog = new Window { Title = "键鼠映射", Owner = owner, WindowStartupLocation = WindowStartupLocation.CenterOwner,
            Width = 460, Height = 620, MinWidth = 350, MinHeight = 320, ShowInTaskbar = false };
        var layout = new DockPanel {Margin = new Thickness(16)};
        var note = new TextBlock {Text = "同一动作可填多个键，用逗号分隔。开启「鼠标与键盘」后，下次启动游戏使用这些键位。",
            TextWrapping = TextWrapping.Wrap, Margin = new Thickness(0,0,0,10)};
        DockPanel.SetDock(note,Dock.Top); layout.Children.Add(note);
        var save = new Button {Content = "保存键位", Margin = new Thickness(0,10,0,0), Padding = new Thickness(8,5,8,5)};
        DockPanel.SetDock(save,Dock.Bottom); layout.Children.Add(save);
        var list = new StackPanel();
        layout.Children.Add(new ScrollViewer {Content = list, VerticalScrollBarVisibility = ScrollBarVisibility.Auto});
        var inputs = new Dictionary<string,TextBox>();
        var patterns = new Dictionary<string,Regex>();
        var initial = new Dictionary<string,string>();
        for (int i = 0; i < Fields.GetLength(0); i++) {
            string name = Fields[i,0], label = Fields[i,1];
            var re = new Regex(@"^([ \t]*" + name + @"[ \t]*=[ \t]*)([^#\r\n]*?)([ \t]*(?:#[^\r\n]*)?)(?=\r?$)",
                RegexOptions.IgnoreCase | RegexOptions.Multiline | RegexOptions.CultureInvariant);
            var match = re.Match(template);
            var line = new DockPanel { Margin = new Thickness(0,2,8,2) };
            line.Children.Add(new TextBlock {Text = label, Width = 145, VerticalAlignment = VerticalAlignment.Center});
            var field = new TextBox { Text = match.Success ? match.Groups[2].Value : "", Padding = new Thickness(4), MaxLength = 100 };
            System.Windows.Automation.AutomationProperties.SetName(field, label);
            patterns.Add(name,re); inputs.Add(name,field); initial.Add(name,field.Text);
            line.Children.Add(field); list.Children.Add(line);
        }
        save.Click += delegate {
            string text = template;
            foreach (var input in inputs) {
                string key = input.Key, value = input.Value.Text.Trim();
                if (value == initial[key]) continue;
                if (!Valid(key,value)) { note.Text = "请检查 " + key + " 的输入。键名示例有 W、Shift、Mouse1 和 0x70。"; input.Value.Focus(); return; }
                Regex re = patterns[key];
                if (re.Matches(text).Count > 1) { note.Text = key + " 有多条定义。请核对 bindings.ini 中的重复定义。"; return; }
                text = re.IsMatch(text) ? re.Replace(text, m => m.Groups[1].Value + value + m.Groups[3].Value, 1)
                                        : text.TrimEnd('\r','\n') + Environment.NewLine + key + " = " + value + Environment.NewLine;
            }
            if (text == template) { dialog.Close(); return; }
            string temp = Path.Combine(folder, "bindings-" + Guid.NewGuid().ToString("N") + ".tmp");
            try {
                if ((File.Exists(path) ? File.ReadAllText(path) : null) != original) {note.Text = "游戏里的键位也有变化。请重新打开此窗口。"; return;}
                File.WriteAllText(temp,text,new UTF8Encoding(false));
                if (original != null) File.Replace(temp,path,null); else File.Move(temp,path);
                dialog.Close();
            } catch (IOException e) { note.Text = e.Message; }
            catch (UnauthorizedAccessException) { note.Text = "当前进度目录无法写入。"; }
            finally { if (File.Exists(temp)) File.Delete(temp); }
        };
        dialog.Content = layout;
        dialog.ShowDialog();
    }
}
