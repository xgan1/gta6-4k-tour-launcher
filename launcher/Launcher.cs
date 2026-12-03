using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.IO.Compression;
using System.Linq;
using System.Reflection;
using System.Security.Cryptography;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Web.Script.Serialization;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Markup;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using System.Xml.Linq;
using Forms = System.Windows.Forms;

internal sealed class Options {
    public string title = "", place = "continue", res = "1440", dlss = "off", fg = "0", lang = "zh-Hans";
    public bool hdr = false, prewarm = true, cheats = true;
    public Dictionary<string,string> advanced = new Dictionary<string,string>();
}

internal class Launcher {
    static readonly string folder = AppDomain.CurrentDomain.BaseDirectory;
    static readonly JavaScriptSerializer json = new JavaScriptSerializer();
    static readonly Encoding utf8 = new UTF8Encoding(false);
    readonly SemaphoreSlim liveSerial = new SemaphoreSlim(1);
    readonly Window w;
    readonly string home, runtime;
    readonly Options opt;
    readonly Dictionary<string,ComboBox> advanced = new Dictionary<string,ComboBox>();
    readonly HashSet<string> liveKeys = new HashSet<string>{"FPS_LINE","PANEL","ADVISOR","SHADOW_LIFT","VEHICLE_AUTO_CENTER","STAGE_TIMES"};
    Process game;
    bool ready, exiting;
    Forms.NotifyIcon tray;
    T Find<T>(string name) where T:class { return (T)w.FindName(name); }
    static Stream Resource(string name) { return Assembly.GetExecutingAssembly().GetManifestResourceStream(name); }
    static string Q(string arg) { return "\"" + arg.Replace("\"","\\\"") + "\""; }
    static void Atomic(string path,string value) {
        string tmp=path+"."+Guid.NewGuid().ToString("N")+".tmp";
        File.WriteAllText(tmp,value,utf8);
        if(File.Exists(path)) File.Replace(tmp,path,null); else File.Move(tmp,path);
    }
    static void Verify(string dir) {
        using(var input=new StreamReader(Resource("Payload.files")))
        using(var sha=SHA256.Create()) {
            string line;
            while((line=input.ReadLine())!=null) {
                string path=Path.Combine(dir,line.Substring(66));
                using(var file=File.OpenRead(path)) {
                    string actual=BitConverter.ToString(sha.ComputeHash(file)).Replace("-","");
                    if(!actual.Equals(line.Substring(0,64),StringComparison.OrdinalIgnoreCase))
                        throw new InvalidDataException("运行组件校验失败。请关闭启动器，移走 " + Path.GetFileName(dir) + " 后重新打开。");
                }
            }
        }
    }
    static string Unpack() {
        string id;
        using(var reader=new StreamReader(Resource("Payload.id"))) id=reader.ReadToEnd().Trim();
        string dest=Path.Combine(folder,"TourRuntime-"+id);
        if(Directory.Exists(dest) && File.Exists(Path.Combine(dest,".ready"))) { Verify(dest); return dest; }
        string tmp=dest+"-"+Guid.NewGuid().ToString("N")+".tmp";
        Directory.CreateDirectory(tmp);
        try {
            using(var stream=Resource("Payload.zip"))
            using(var archive=new ZipArchive(stream,ZipArchiveMode.Read)) {
                foreach(var entry in archive.Entries) {
                    string path=Path.GetFullPath(Path.Combine(tmp,entry.FullName));
                    if(!path.StartsWith(tmp+Path.DirectorySeparatorChar,StringComparison.OrdinalIgnoreCase))
                        throw new InvalidDataException("无效的内置资源路径");
                    Directory.CreateDirectory(Path.GetDirectoryName(path));
                    entry.ExtractToFile(path);
                }
            }
            File.WriteAllText(Path.Combine(tmp,".ready"),id);
            try { Directory.Move(tmp,dest); }
            catch(IOException) { if(!File.Exists(Path.Combine(dest,".ready"))) throw; }
        } finally { if(Directory.Exists(tmp)) Directory.Delete(tmp,true); }
        return dest;
    }
    static string DetectTitle(string root) {
        const string name="game_scarlett_master.exe";
        foreach(var dir in new[]{root,Path.GetDirectoryName(root.TrimEnd('\\'))}.Where(d=>!String.IsNullOrEmpty(d))) {
            string direct=Path.Combine(dir,name);
            if(File.Exists(direct)) return direct;
            if(Path.GetPathRoot(dir).TrimEnd('\\').Equals(dir.TrimEnd('\\'),StringComparison.OrdinalIgnoreCase)) continue;
            try {
                foreach(var child in Directory.EnumerateDirectories(dir).Take(160)) {
                    string p=Path.Combine(child,name);
                    if(File.Exists(p)) return p;
                }
            } catch(UnauthorizedAccessException) {}
        }
        return "";
    }
    Launcher(string dir,string data) {
        runtime=dir; home=data;
        string config=Path.Combine(home,"options.json");
        opt=File.Exists(config)?json.Deserialize<Options>(File.ReadAllText(config)):new Options();
        if(!File.Exists(config) && !File.Exists(Path.Combine(home,"last-visit.txt"))) opt.place="beach";
        if(opt.advanced==null) opt.advanced=new Dictionary<string,string>();
        if(!File.Exists(opt.title)) opt.title=DetectTitle(folder);
        using(var stream=Resource("Launcher.xaml")) w=(Window)XamlReader.Load(stream);
        var art=new BitmapImage();
        using(var stream=Resource("Sunset.jpg")) { art.BeginInit();art.CacheOption=BitmapCacheOption.OnLoad;art.StreamSource=stream;art.EndInit();art.Freeze(); }
        Find<Image>("Art").Source=art;
        OptionsBox("Place",opt.place,"continue=继续上次游览","beach=东海滩 · 午后步行 · 49.50%","night-road=夜间驾驶 · 旅馆车位","day-road=白天驾驶 · 同一车位","airport=沃森湾机场 · 机库外 · 70.29%","cheat-visit=街边 · 秘籍体验");
        OptionsBox("SizeChoice",opt.res,"1440=2K · 2560 × 1440","4k=4K · 3840 × 2160");
        OptionsBox("Scaling",opt.dlss,"off=原生渲染","quality=DLSS 质量","balanced=DLSS 均衡","performance=DLSS 性能","dlaa=DLAA");
        OptionsBox("Generation",opt.fg,"0=关闭","2=2×","3=3×","4=4×");
        OptionsBox("LanguageChoice",opt.lang,"zh-Hans=简体中文","en-US=English","system=跟随系统");
        Find<CheckBox>("Hdr").IsChecked=opt.hdr;Find<CheckBox>("Cheats").IsChecked=opt.cheats;Find<CheckBox>("Prewarm").IsChecked=opt.prewarm;
        Find<TextBlock>("Status").ToolTip="运行时可关闭窗口收起到托盘。";
        foreach(string n in new[]{"Hdr","Cheats","Prewarm"}) Find<CheckBox>(n).Click+=(s,e)=>Save();
        Find<TextBlock>("CheatText").Text=File.ReadAllText(Path.Combine(runtime,"host","cheats.txt"),Encoding.UTF8);
        Find<Button>("Browse").Click+=(s,e)=>Browse();
        Find<Button>("Launch").Click+=(s,e)=>Start(false);
        Find<Button>("GetSdk").Click+=(s,e)=>Start(true);
        Find<Button>("OpenData").Click+=(s,e)=>Process.Start("explorer.exe",Q(home));
        Find<Button>("Bindings").Click+=(s,e)=>{string player=Path.Combine(home,"player");Directory.CreateDirectory(player);LauncherBindings.Edit(w,player,Path.Combine(runtime,"host","bindings.ini"));};
        ShowPath();
        foreach(var group in XDocument.Load(Path.Combine(runtime,"host","settings.xml")).Root.Elements("group")) {
            var panel=new StackPanel{Margin=new Thickness(8,2,7,8)};
            foreach(var field in group.Elements("field")) {
                string key=(string)field.Attribute("key");
                bool live=liveKeys.Contains(key);
                panel.Children.Add(new TextBlock{Text=(string)field.Attribute("label")+(live?" · 实时":""),Foreground=Brushes.WhiteSmoke,Margin=new Thickness(0,8,0,4)});
                var box=new ComboBox();
                string selected;
                if(!opt.advanced.TryGetValue(key,out selected)) selected="@";
                var values=new List<string>{"@=跟随 3.0 默认值"};
                values.AddRange(((string)field.Attribute("values")).Split('|'));
                if(key=="FPS_LINE"||key=="PANEL"||key=="ADVISOR") values[0]="@=默认关闭";
                Fill(box,selected,values);
                box.SelectionChanged+=async (s,e)=>{
                    if(!ready)return;
                    Save();
                    if(game==null)return;
                    if(!live){Status("已保存，下次启动生效。");return;}
                    string v=Value(box);
                    if(v=="@") { v=key=="SHADOW_LIFT"||key=="FPS_LINE"||key=="PANEL"||key=="ADVISOR"?"0":""; }
                    else if(v==(string)field.Attribute("blank")) v="";
                    await SendLive(key,v);
                };
                panel.Children.Add(box);advanced[key]=box;
            }
            Find<StackPanel>("MenuGroups").Children.Add(new Expander{Header=(string)group.Attribute("title"),Content=panel,Foreground=Brushes.MistyRose,Margin=new Thickness(0,4,0,0)});
        }
        ready=true;
    }
    void OptionsBox(string name,string selected,params string[] values) {
        var box=Find<ComboBox>(name);Fill(box,selected,values);
        box.SelectionChanged+=(s,e)=>{if(ready){Save(); if(game!=null) Status("已保存，下次启动生效。");}};
    }
    static void Fill(ComboBox box,string selected,IEnumerable<string> values) {
        foreach(string row in values) {int i=row.IndexOf('=');var item=new ComboBoxItem{Tag=row.Substring(0,i),Content=row.Substring(i+1)};box.Items.Add(item);if((string)item.Tag==selected)box.SelectedItem=item;}
        if(box.SelectedItem==null)box.SelectedIndex=0;
    }
    static string Value(ComboBox b){return (string)((ComboBoxItem)b.SelectedItem).Tag;}
    void Save(){
        if(!ready)return;
        opt.place=Value(Find<ComboBox>("Place"));opt.res=Value(Find<ComboBox>("SizeChoice"));
        opt.dlss=Value(Find<ComboBox>("Scaling"));opt.fg=Value(Find<ComboBox>("Generation"));opt.lang=Value(Find<ComboBox>("LanguageChoice"));
        opt.hdr=Find<CheckBox>("Hdr").IsChecked==true; opt.cheats=Find<CheckBox>("Cheats").IsChecked==true;opt.prewarm=Find<CheckBox>("Prewarm").IsChecked==true;
        foreach(var x in advanced) opt.advanced[x.Key]=Value(x.Value);
        Atomic(Path.Combine(home,"options.json"),json.Serialize(opt));
    }
    async Task SendLive(string key,string value){
        var active=game; await liveSerial.WaitAsync();
        try{
            if(active==null||active!=game)return;
            string sessionName=File.ReadAllText(Path.Combine(home,"session.txt")).Trim();
            if(!System.Text.RegularExpressions.Regex.IsMatch(sessionName,@"^\d{8}-\d{6}-[a-f0-9]{6}$"))return;
            string session=Path.Combine(home,"sessions",sessionName), ack=Path.Combine(session,"live.ack");
            if(!File.Exists(Path.Combine(session,"live.status"))){Status("已保存；游戏出帧后可实时调整。");return;}
            string id=Guid.NewGuid().ToString("N");
            Atomic(Path.Combine(session,"live.request"),id+" VICTORY_"+key+"="+value);
            for(int i=0;i<24 && active==game;i++){await Task.Delay(180);if(!File.Exists(ack))continue;
                string reply=File.ReadAllText(ack).Trim();if(reply.StartsWith(id+" ")){Status(reply.EndsWith(" applied")?"游戏已确认，设置已生效。":"本次未应用，设置已保存。");return;}}
            Status("已保存，暂未收到游戏确认。");
        }catch(IOException){Status("设置已保存，游戏尚未就绪。");}finally{liveSerial.Release();}
    }
    void ShowPath(){var t=Find<TextBlock>("TitlePath");t.Text=File.Exists(opt.title)?"游戏目录已就绪":"首次使用请选择本机游戏主程序";t.ToolTip=opt.title;}
    bool Browse(){var pick=new Microsoft.Win32.OpenFileDialog{Title="选择本机 1.0.2.1 游戏主程序",Filter="游戏主程序|game_scarlett_master.exe"};if(pick.ShowDialog(w)!=true)return false;opt.title=pick.FileName;ShowPath();Save();return true;}
    void Status(string s){Find<TextBlock>("Status").Text=s;}
    void Start(bool sdk){
        if(game!=null)return;
        if(!sdk && !File.Exists(opt.title) && !Browse())return;
        Save();
        if(!sdk && opt.fg!="0"&&opt.dlss=="off"){Status("开启 NVIDIA 补帧前，请先选择 DLSS 或 DLAA。");return;}
        string exe=sdk?Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.System),"WindowsPowerShell","v1.0","powershell.exe"):Path.Combine(runtime,"python","python.exe");
        string args=sdk?"-NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File "+Q(Path.Combine(runtime,"host","get-nvidia-sdks.ps1"))+" -To "+Q(Path.Combine(home,"nvidia-sdk"))+" -RayReconstruction":"-I -B "+Q(Path.Combine(runtime,"host","session.py"))+" --home "+Q(home);
        var psi=new ProcessStartInfo(exe,args){WorkingDirectory=runtime,UseShellExecute=false,CreateNoWindow=true,RedirectStandardOutput=true,RedirectStandardError=true,StandardOutputEncoding=utf8,StandardErrorEncoding=utf8};
        var p=new Process{StartInfo=psi,EnableRaisingEvents=true};string last="";
        DataReceivedEventHandler line=(s,e)=>{if(!String.IsNullOrWhiteSpace(e.Data))w.Dispatcher.BeginInvoke(new Action(()=>{last=e.Data;if(game==p)Status(last);}));};
        p.OutputDataReceived+=line;p.ErrorDataReceived+=line;
        p.Exited+=(s,e)=>w.Dispatcher.BeginInvoke(new Action(()=>{p.WaitForExit();int rc=p.ExitCode;game=null;Find<Button>("Launch").IsEnabled=true;Find<Button>("GetSdk").IsEnabled=true;
            if(rc==0 && last.StartsWith("基础帧均值"))Status(last);
            else if(rc==0)Status(sdk?"NVIDIA 组件已准备好。":"游戏已退出，进度和日志保存在「存档与日志」。");
            else Status("运行未完成（"+rc+"） "+last);p.Dispose();}));
        try{if(!sdk && File.Exists(Path.Combine(home,"session.txt")))File.Delete(Path.Combine(home,"session.txt"));p.Start();game=p;p.BeginOutputReadLine();p.BeginErrorReadLine();
            Find<Button>("Launch").IsEnabled=false;Find<Button>("GetSdk").IsEnabled=false;Status(sdk?"正在获取 NVIDIA 官方组件…":"正在准备游戏…");}
        catch(Exception ex){game=null;Status(ex.Message);}
    }
    void Run(){
        tray=new Forms.NotifyIcon{Icon=System.Drawing.Icon.ExtractAssociatedIcon(Assembly.GetExecutingAssembly().Location),Text="GTA6 4K Tour Launcher · 游览版 3.0",Visible=true};
        Action show=()=>{w.Show();w.WindowState=WindowState.Normal;w.Activate();};
        var menu=new Forms.ContextMenuStrip();menu.Items.Add("打开启动器",null,(s,e)=>show());
        menu.Items.Add("退出",null,(s,e)=>{
            if(game!=null && MessageBox.Show(w,"当前会话仍在运行。结束本次会话并退出启动器？","退出",MessageBoxButton.YesNo)!=MessageBoxResult.Yes)return;
            if(game!=null){try{Process.Start(new ProcessStartInfo(Path.Combine(Environment.SystemDirectory,"taskkill.exe"),"/PID "+game.Id+" /T /F"){UseShellExecute=false,CreateNoWindow=true}).WaitForExit();}catch(InvalidOperationException){}}
            exiting=true;w.Close();
        });
        tray.ContextMenuStrip=menu;tray.DoubleClick+=(s,e)=>show();
        w.Closing+=(s,e)=>{if(!exiting){e.Cancel=true;w.Hide();}};
        try{new Application().Run(w);}finally{tray.Visible=false;tray.Dispose();menu.Dispose();}
    }
    [STAThread] static int Main(string[] args) {
        try {
            string runtime=Unpack();
            if(args.Contains("--unpack-only"))return 0;
            bool test=args.Contains("--ui-check");
            using(var mutex=new Mutex(false,"Local\\VIctoryTour30-"+Path.GetFileName(runtime))) {
                if(!test && !mutex.WaitOne(0)) {MessageBox.Show("启动器已打开，可从右下角托盘恢复。");return 0;}
                string home=Path.Combine(folder,"TourData");Directory.CreateDirectory(home);
                var launcher=new Launcher(runtime,home);if(test)return 0;
                launcher.Run();return 0;
            }
        }catch(Exception e){
            if(args.Length>0){Console.Error.WriteLine(e);return 1;}
            MessageBox.Show(e.Message,"游览启动器 3.0");return 1;
        }
    }
}