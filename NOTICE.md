# 来源与致谢

VIctory 游览启动器 3.0 是独立的个人项目。中文启动器、手柄转发、地点副本、预热流程和 3.0 调优组合来自本地游览项目。公开版在这套实现上增加随身运行包，并将渲染器的菜单与诊断快捷键交给启动器管理。

- 窗口、图形翻译和运行时基于 Kemerd 的 Broadside-RT 测试版 14，包含本项目的游览版 3.0 调优。[Kemerd / Broadside-RT](https://github.com/Kemerd/Broadside-RT)
- 感谢 VIctory-NVIDIA 和原始 VIctory 的作者与贡献者。[TrustNo1 / VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA) · [Marvisak / VIctory](https://github.com/Marvisak/VIctory)
- Foxhound 的预热流程为本项目的对照测试提供了参考。公开版使用 Broadside-RT 的渲染器。[readmet3xt-lab / Foxhound](https://github.com/readmet3xt-lab/foxhound)
- Nintendo Pro 手柄识别使用 SDL 3，遵循 zlib 许可。Python 嵌入版遵循随运行库附带的 PSF 许可。[SDL](https://github.com/libsdl-org/SDL) · [Python](https://www.python.org/)
- 可选 NVIDIA DLSS 组件由玩家按需从 NVIDIA 获取，受 NVIDIA 自己的许可约束。[NVIDIA Streamline](https://github.com/NVIDIA-RTX/Streamline)

启动器和渲染器代码按 GPL-3.0-or-later 提供。完整文本见 LICENSE。测试存档取自本地单人游览进度，仅提供游戏状态。平台、游戏及厂商标识归各权利人所有。
渲染器 Rust 依赖的项目、版权声明和许可原文收录在运行包的 licenses/THIRD-PARTY.txt（源码内为 host/THIRD-PARTY.txt）。
