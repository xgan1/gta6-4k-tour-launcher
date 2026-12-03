# GTA6 4K Tour Launcher

游览启动器 3.0。可在 [Releases](https://github.com/xgan1/gta6-4k-tour-launcher/releases/latest) 下载 Windows x64 启动器。

个人制作的 Windows x64 游览启动器。将 EXE 放在空间充足、可写入的本地磁盘上，双击即可。首次选择自己游戏目录内的 game_scarlett_master.exe（配套资源版本 1.0.2.1），再选地点并点击「启动游戏」。若 EXE 放在游戏目录旁，启动器会尝试自动识别。需要兼容的 Direct3D 12 硬件；本地调优基于 NVIDIA 显卡。

## 游览

「继续上次游览」载入上一次地点副本的进度。选择示例会重新复制一份，原始示例可反复测试。随包附白天车位、夜间车位、午后东海滩、沃森湾机场附近和街边秘籍体验。东海滩采用第三章 49.50% 的实玩回存。机场采用第四章 70.29% 的机库外存档，读档后朝东北找铁丝网缺口和低矮机库，也可以在开阔地用秘籍召唤单桨飞机。

在启动器展开「单人秘籍与手柄」可查看手机输入法和快捷键。召唤载具、加钱、护甲、无限弹药都列有输入序列。Switch Pro 可用截图键加十字键输入四条常用秘籍。不同剧情阶段能接受的秘籍可能有差别。启用秘籍后游戏可能暂停本局存档和成就。

3.0 保留 1536 MB 显存余量，槽位清理未回收到空间时歇 15 秒。首次进入新场景会建立本机缓存；后续启动按已记录的管线增量预热。分辨率、DLSS、HDR 和启动地点在下次启动时生效。可在中文设置里手动打开帧率行，或使用显卡自己的统计工具。若需要 DLSS，请先使用「获取 NVIDIA 组件」。

关闭窗口会收入系统托盘，右键「退出」关闭启动器。TourData 位于 EXE 旁，包含用户的独立游览进度、管线缓存和每局日志。TourRuntime-* 是当前发布的配套运行组件。移动文件时可把三个一起移动。随包不含游戏主程序、游戏资源或厂商 SDK。

## 从源码构建

Windows x64，Visual Studio C++ Desktop Build Tools 与 Windows SDK、.NET Framework 4.8、Rust（版本由 renderer/rust-toolchain.toml 指定）。在项目根目录运行以下 PowerShell 命令，成品将写入 `dist/GTA6-4K-Tour-Launcher.exe`。

```powershell
.\Build.ps1
```

可用 -Work 选择编译缓存位置，-Output 指定最终 EXE。首次构建会下载 Rust 依赖、校验固定版本的 Python 嵌入包和 SDL；使用者直接运行成品，无需编译环境。

launcher 放置 WPF 界面和启动器源代码，host 放置离线会话、预热和手柄实现，renderer 是本次构建使用的 3.0 源码，sample-saves 是筛选过的单人样例。渲染器在零网络能力的 Windows AppContainer 中启动，只对所选游戏资源和配套程序设置读取权限。用户进度写入独立目录。项目作者和各组件许可见 NOTICE.md、LICENSE。