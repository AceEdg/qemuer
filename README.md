# QemuEr

Rust + egui 写的 QEMU 前端。左侧填参数，点「启动」，QEMU 自己的显示窗口会弹出来；关掉那个窗口虚拟机就结束。

不是 `virt-manager` 那种全功能管理套件，就是一个**能用的启动器 + 参数面板**。所有参数都经过真实 QEMU（Windows 版 11.2）逐项验证，界面上不会拼出已知会被 QEMU 拒绝的命令行。

## 功能

- **多虚拟机配置列表**：新建 / 复制 / 删除 / 重命名，每台一个 JSON 文件（`%APPDATA%\qemu-gui\vms\`），旧版单配置自动迁移；运行中的虚拟机在列表里标 ●
- **QMP 优雅关机**：启动时自动挂 QMP，「关机」给客户机发 ACPI 事件由其正常关机，失败自动回退强杀；「强制停止」= 断电
- **快照管理**：qcow2 内部快照的创建 / 回滚 / 删除（要求 VM 停止、磁盘为 qcow2）
- 启动 / 停止 `qemu-system-x86_64`，实时抓取 QEMU 的 stdout / stderr 到界面里
- 创建磁盘镜像（`qemu-img create`：qcow2 / raw，1~8192 GiB，可选预分配元数据）
- 配置项：内存、CPU 核心与型号、机器类型（q35 / pc）、加速器（whpx / tcg）、显卡（std / virtio / vga-gl / vmware / qxl）、显示后端（默认 / gtk / sdl / none / vnc）、磁盘镜像与总线（ide / sata / virtio / scsi）、安装 ISO、启动顺序、NAT 网络与网卡型号、USB 平板、RTC 本地时间、TCG 多线程、可选固件、任意额外参数
- 自动探测 `qemu-system-x86_64.exe` 和 `qemu-img.exe`，也可手动指定
- 命令预览：启动前就能看到拼出来的完整命令行，可一键复制
- 配置自动保存到 `%APPDATA%\QemuEr\`（多台虚拟机在 `vms\` 子目录，每台一个 JSON；旧版 `%APPDATA%\qemu-gui` 的配置会自动迁移）

## 需要先装

1. **Rust**：<https://rustup.rs>（Windows 选 MSVC toolchain，会提示装 Visual Studio Build Tools 里的「使用 C++ 的桌面开发」）
2. **QEMU for Windows**：<https://qemu.weilnetz.de/w64/> 或 <https://www.qemu.org/download/#windows>
   装完把 `C:\Program Files\qemu` 加进 PATH，或直接在界面里浏览选 `qemu-system-x86_64.exe`

## 构建 / 运行

```powershell
cargo run --release
```

或双击 `build.bat`，产物在 `target\release\qemuer.exe`。release 版是 GUI 子系统，不带控制台窗口。

首次编译要拉 eframe / egui 的依赖，几分钟。

## 用法

1. 「QEMU 程序」确认路径正确（点「检测 QEMU」）
2. 没有磁盘镜像就点「新建磁盘镜像…」；有的话直接「浏览」选 `qcow2` / `raw`
3. 装系统再选「光盘 ISO」，勾「优先从光盘启动」
4. 内存 / 核心数按机器给，点「启动」

## 命令行模式

```powershell
# 只打印将要执行的完整命令行，不启动界面（仅 debug 构建有输出）
cargo run -- --print-args
cargo run -- --print-args --config C:\path\to\vm.json

# 命令行创建磁盘镜像（release 版可用）
qemuer.exe --create-disk D:\vm\disk.qcow2 --size 64 [--format raw] [--prealloc] [--qemu "C:\Program Files\qemu\qemu-system-x86_64.exe"]

# QMP 调试：向运行中的 VM 执行一条 QMP 命令
qemuer.exe --qmp 44450 query-status

# 快照操作（VM 须停止，磁盘须 qcow2）
qemuer.exe --snap D:\vm\disk.qcow2 list
qemuer.exe --snap D:\vm\disk.qcow2 create clean-system
qemuer.exe --snap D:\vm\disk.qcow2 apply clean-system
qemuer.exe --snap D:\vm\disk.qcow2 delete clean-system
```

## 已知坑（重要，全部实测过）

- **加速器**：默认「自动」不传 `-accel`。想开硬件加速，先在 Windows 里启用「Windows 虚拟机监控程序平台」：
  ```powershell
  dism /online /enable-feature /featurename:HypervisorPlatform /all
  ```
  重启后把加速器选 `whpx`。没有 WHPX 就留在 `tcg`，慢但一定能跑。
  （QEMU 官方 Windows 构建只有 tcg / whpx；haxm 已被移除，kvm 是 Linux 专属。）
- **CPU 型号 `host`** 只在 `-accel whpx`（或 Linux kvm）下有效，直接用会报
  `CPU model 'host' requires KVM or HVF`。本程序会在你选 `host` 时自动补上 `-accel whpx`。
  拿不准就用 `max`。
- **TCG 多线程**：勾选后为 `-accel tcg,thread=multi`（仅 tcg 加速器时可勾）。
  whpx 不认这个参数，会报 `Property 'whpx-accel.thread' not found`，所以选 whpx 时自动剥离。
- **磁盘总线**：QEMU 的 `-drive if=` 根本没有 `sata` 这个值（`unsupported bus type 'sata'`），
  本程序对 `sata` 的处理是 `if=none,id=hd0` + `-device ide-hd,drive=hd0`（挂到 AHCI）。
  最兼容的是 `ide`（q35 / pc 都行）；`scsi` 走 virtio-scsi-pci。
  新装 Windows 用 `virtio` 磁盘会找不到硬盘，需要另加载 virtio 驱动。
- **USB 平板**：`-device usb-tablet` 需要先有 USB 控制器，否则报 `No 'usb-bus' bus found`。
  本程序会自动先加 `-usb`。
- **显卡 `vga-gl`（VirGL）**：自动补 `-display sdl,gl=on`（默认）；
  Windows 官方构建的 `gtk,gl=on` 在部分机器上起不来，能用时才显式选 gtk；
  显示后端选 none / vnc 时自动退回普通 `virtio-vga`。
  **3D 透传只有 Linux 客机能用**（客户机渲染器会显示 `virgl (你的显卡)`）；
  Windows 客机没有 VirGL 驱动，`virtio-gpu` 系列在 Windows 里只有 2D。
- **停止 = 断电**。这个按钮直接杀进程，客户机里没保存的东西会丢。正常关机请进客户机点关机。
- **中文字体**：界面会去 `C:\Windows\Fonts` 找 等线/黑体/微软雅黑 渲染中文，找不到就退回默认字体。

## 代码结构

```
src/main.rs    入口；--print-args / --create-disk 命令行模式
src/app.rs     界面：工具条、配置面板、新建磁盘对话框、命令预览、日志
src/qemu.rs    配置模型、命令行拼装、QEMU/qemu-img 探测、磁盘创建、子进程与日志管道
src/fonts.rs   从系统加载 CJK 字体给 egui
```

MIT License（见 LICENSE）
