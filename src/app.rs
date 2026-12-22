//! 主界面：配置面板 + 命令预览 + 运行输出。

use std::time::{Duration, Instant};

use egui::{Color32, RichText};

use crate::qemu::{self, LogHandle, VmConfig, VmProcess};

const CPU_MODELS: &[&str] = &[
    "默认",
    "max",
    "host",
    "qemu64",
    "Skylake-Client",
    "Haswell",
    "EPYC",
];
const MACHINES: &[&str] = &["q35", "pc"];
const ACCELS: &[&str] = &["自动", "whpx", "tcg"];
const VGAS: &[&str] = &["std", "virtio", "vga-gl", "vmware", "qxl", "none"];
const DISPLAYS: &[&str] = &["默认", "gtk", "sdl", "none", "vnc"];
const BUSES: &[&str] = &["ide", "sata", "virtio", "scsi"];
const NETS: &[&str] = &["e1000", "virtio", "rtl8139"];

const DISK_FILTERS: &[&str] = &["qcow2", "qcow", "img", "raw", "vhd", "vhdx", "vdi", "vmdk"];
const ISO_FILTERS: &[&str] = &["iso", "img"];
const EXE_FILTERS: &[&str] = &["exe"];
const BIOS_FILTERS: &[&str] = &["fd", "bin", "rom"];
const DISK_FORMATS: &[&str] = &["qcow2", "raw"];

/// 新建磁盘镜像对话框的状态
struct DiskCreate {
    path: String,
    /// 虚拟机专属目录下的默认路径（「用虚拟机目录」按钮恢复用）
    default_path: String,
    format: String,
    gib: u32,
    prealloc: bool,
}

impl DiskCreate {
    fn for_vm(vm_name: &str) -> Self {
        let default_path = qemu::vm_disk_dir(vm_name)
            .map(|d| {
                d.join(format!(
                    "{}.qcow2",
                    qemu::sanitize_vm_name(vm_name)
                ))
                .to_string_lossy()
                .into_owned()
            })
            .unwrap_or_default();
        Self {
            path: default_path.clone(),
            default_path,
            format: "qcow2".to_owned(),
            gib: 64,
            prealloc: false,
        }
    }
}

pub struct QemuApp {
    /// 当前正在编辑的配置（vms[sel] 的编辑镜像）
    cfg: VmConfig,
    vms: Vec<VmConfig>,
    sel: usize,
    store: qemu::VmStore,
    /// 上次落盘时的 VM 名，用于重命名时清理旧文件
    saved_name: String,
    /// 正在运行的 VM 名（当前版本同时只跑一台）
    running_name: Option<String>,
    proc: Option<VmProcess>,
    log: LogHandle,
    status: String,
    status_bad: bool,
    last_cmd: String,
    last_saved: String,
    last_save_at: Instant,
    show_about: bool,
    disk_dlg: Option<DiskCreate>,
    rename_dlg: Option<String>,
    /// 已发出优雅关机信号，等待客户机自己退出
    shutdown_since: Option<Instant>,
    // 快照管理对话框
    snap_open: bool,
    snap_loaded: bool,
    snap_name: String,
    snap_list: Vec<qemu::Snapshot>,
}

impl QemuApp {
    pub fn new() -> Self {
        let store = qemu::VmStore::new();
        let mut vms = store.load_all();
        if vms.is_empty() {
            // 旧版单配置迁移，或者全新安装给一台默认虚拟机
            let mut first = qemu::load_config().unwrap_or_default();
            if first.qemu_path.trim().is_empty() {
                if let Some(found) = qemu::find_qemu() {
                    first.qemu_path = found;
                }
            }
            first.sanitize();
            let _ = store.save(&first, "", &[]);
            vms.push(first);
        }
        for v in &mut vms {
            v.sanitize();
        }

        let cfg = vms[0].clone();
        let last_saved = serde_json::to_string(&cfg).unwrap_or_default();
        let status = if cfg.qemu_path.is_empty() {
            "没找到 QEMU。请安装 QEMU，或点“检测 QEMU” / 手动选择 qemu-system-x86_64.exe。".to_owned()
        } else {
            "就绪".to_owned()
        };
        let saved_name = cfg.name.clone();

        Self {
            cfg,
            vms,
            sel: 0,
            store,
            saved_name,
            running_name: None,
            proc: None,
            log: LogHandle::new(),
            status,
            status_bad: false,
            last_cmd: String::new(),
            last_saved,
            last_save_at: Instant::now(),
            show_about: false,
            disk_dlg: None,
            rename_dlg: None,
            shutdown_since: None,
            snap_open: false,
            snap_loaded: false,
            snap_name: String::new(),
            snap_list: Vec::new(),
        }
    }

    // ───────────────────────── 生命周期 ─────────────────────────

    fn poll_process(&mut self) {
        let finished = match &mut self.proc {
            Some(p) => p.try_finished(),
            None => return,
        };

        if let Some(code) = finished {
            self.proc = None;
            self.running_name = None;
            self.shutdown_since = None;
            self.status = match code {
                Some(c) => format!("虚拟机已退出（退出码 {}）。", c),
                None => "虚拟机已退出。".to_owned(),
            };
            self.status_bad = code.map(|c| c != 0).unwrap_or(true);
            self.log.push(format!("—— 进程结束：{} ——", self.status));
        } else if let Some(since) = self.shutdown_since {
            if since.elapsed() > Duration::from_secs(60) {
                self.status = "已发送关机信号但客户机还没退出——可能没有响应 ACPI，可点「强制停止」。".to_owned();
                self.status_bad = true;
            }
        }
    }

    /// 把当前编辑内容写回列表与磁盘；名字变了会清理旧文件。
    fn commit_now(&mut self) {
        if self.sel >= self.vms.len() {
            return;
        }
        let name = self.cfg.name.trim().to_owned();
        if name.is_empty() {
            self.status = "虚拟机名称不能为空。".to_owned();
            self.status_bad = true;
            return;
        }
        let dup = self
            .vms
            .iter()
            .enumerate()
            .any(|(i, v)| i != self.sel && v.name.trim() == name);
        if dup {
            self.status = format!("名称“{}”和其他虚拟机重复，改一个再保存。", name);
            self.status_bad = true;
            return;
        }

        self.vms[self.sel] = self.cfg.clone();
        let names: Vec<String> = self.vms.iter().map(|v| v.name.clone()).collect();
        let prev = std::mem::replace(&mut self.saved_name, name);
        match self.store.save(&self.cfg, &prev, &names) {
            Ok(()) => {
                self.last_saved = serde_json::to_string(&self.cfg).unwrap_or_default();
            }
            Err(e) => {
                self.saved_name = prev;
                self.status = format!("配置保存失败：{}", e);
                self.status_bad = true;
            }
        }
    }

    /// 配置有改动就落盘，避免关窗口时丢配置（限流 800ms）。
    fn autosave(&mut self) {
        if self.last_save_at.elapsed() < Duration::from_millis(800) {
            return;
        }
        self.last_save_at = Instant::now();
        let Ok(cur) = serde_json::to_string(&self.cfg) else {
            return;
        };
        if cur != self.last_saved {
            self.commit_now();
        }
    }

    fn force_save(&mut self) {
        self.commit_now();
    }

    // ───────────────────────── 虚拟机列表 ─────────────────────────

    fn switch_vm(&mut self, idx: usize) {
        if idx == self.sel || idx >= self.vms.len() {
            return;
        }
        self.commit_now();
        self.sel = idx;
        self.cfg = self.vms[idx].clone();
        self.saved_name = self.cfg.name.clone();
        self.last_saved = serde_json::to_string(&self.cfg).unwrap_or_default();
        self.status = format!("已切换到「{}」。", self.cfg.name);
        self.status_bad = false;
        self.snap_loaded = false;
    }

    fn add_vm(&mut self, duplicate: bool) {
        self.commit_now();

        let mut c = if duplicate {
            let mut c = self.cfg.clone();
            c.name = format!("{} 副本", self.cfg.name);
            c
        } else {
            let mut c = VmConfig::default();
            c.qemu_path = self.cfg.qemu_path.clone();
            c
        };

        let base = c.name.clone();
        let mut n = 1;
        while self.vms.iter().any(|v| v.name.trim() == c.name.trim()) {
            n += 1;
            c.name = format!("{} {}", base, n);
        }

        self.vms.push(c.clone());
        self.sel = self.vms.len() - 1;
        self.cfg = c;
        self.saved_name = self.cfg.name.clone();
        self.last_saved = serde_json::to_string(&self.cfg).unwrap_or_default();
        self.commit_now();
        self.status = format!("已创建「{}」。", self.cfg.name);
        self.status_bad = false;
    }

    fn delete_vm(&mut self) {
        if self.vms.len() <= 1 {
            self.status = "至少要保留一个虚拟机配置。".to_owned();
            self.status_bad = true;
            return;
        }
        let name = self.vms[self.sel].name.clone();
        if self.running_name.as_deref() == Some(name.as_str()) {
            self.status = "这台虚拟机正在运行，先停止再删除。".to_owned();
            self.status_bad = true;
            return;
        }
        if let Err(e) = self.store.delete(&name) {
            self.status = format!("删除配置文件失败：{}", e);
            self.status_bad = true;
            return;
        }
        self.vms.remove(self.sel);
        self.sel = 0;
        self.cfg = self.vms[0].clone();
        self.saved_name = self.cfg.name.clone();
        self.last_saved = serde_json::to_string(&self.cfg).unwrap_or_default();
        self.status = format!("已删除「{}」。", name);
        self.status_bad = false;
    }

    // ───────────────────────── 动作 ─────────────────────────

    fn detect_qemu(&mut self) {
        match qemu::find_qemu() {
            Some(path) => {
                self.status = format!("已找到：{}", path);
                self.status_bad = false;
                self.cfg.qemu_path = path;
                self.force_save();
            }
            None => {
                self.status =
                    "PATH 和常见安装目录里都没有 qemu-system-x86_64.exe。".to_owned();
                self.status_bad = true;
            }
        }
    }

    fn start_vm(&mut self, ctx: &egui::Context) {
        if self.proc.is_some() {
            self.status = format!(
                "「{}」正在运行。当前版本一次只能跑一台，先停止再启动。",
                self.running_name.clone().unwrap_or_default()
            );
            self.status_bad = true;
            return;
        }
        self.cfg.sanitize();

        if self.cfg.qemu_path.trim().is_empty() {
            if let Some(found) = qemu::find_qemu() {
                self.cfg.qemu_path = found;
            }
        }
        if self.cfg.qemu_path.trim().is_empty() {
            self.status = "启动失败：还没有指定 QEMU 可执行文件。".to_owned();
            self.status_bad = true;
            return;
        }
        if self.cfg.disk.trim().is_empty() && self.cfg.iso.trim().is_empty() {
            self.status = "启动失败：至少需要一个磁盘镜像或安装 ISO。".to_owned();
            self.status_bad = true;
            return;
        }

        let args = self.cfg.build_args();
        self.last_cmd = qemu::format_cmdline(&self.cfg.qemu_path, &args);
        self.log.clear();
        self.log.push(format!("$ {}", self.last_cmd));
        self.log.push(String::new());

        match qemu::spawn(&self.cfg.qemu_path, &args, &self.log, ctx.clone()) {
            Ok(p) => {
                self.status = if self.cfg.display.trim() == "vnc" {
                    format!(
                        "「{}」已启动（PID {}）。VNC 地址：127.0.0.1:5900。",
                        self.cfg.name, p.pid
                    )
                } else {
                    format!("「{}」已启动（PID {}）。关掉 QEMU 窗口即退出。", self.cfg.name, p.pid)
                };
                self.status_bad = false;
                self.running_name = Some(self.cfg.name.clone());
                self.shutdown_since = None;
                self.proc = Some(p);
            }
            Err(e) => {
                self.status = format!("启动失败：{}", e);
                self.status_bad = true;
                self.log.push(format!("启动失败：{}", e));
            }
        }
        self.force_save();
    }

    /// 优雅关机：QMP 发 ACPI 关机事件；失败自动回退强杀。
    fn shutdown_vm(&mut self) {
        let Some(p) = &self.proc else {
            return;
        };
        let Some(port) = p.qmp_port else {
            self.status = "这台虚拟机没有 QMP 端口，只能强制停止。".to_owned();
            self.status_bad = true;
            return;
        };
        match qemu::qmp_powerdown(port) {
            Ok(()) => {
                self.shutdown_since = Some(Instant::now());
                self.status = "已发送 ACPI 关机信号，等待客户机自己关机；不想等可点「强制停止」。".to_owned();
                self.status_bad = false;
                self.log.push("—— QMP system_powerdown 已发送 ——".to_owned());
            }
            Err(e) => {
                self.status = format!("优雅关机失败（{}），改为强制停止。", e);
                self.status_bad = true;
                self.stop_vm();
            }
        }
    }

    fn stop_vm(&mut self) {
        let Some(mut p) = self.proc.take() else {
            return;
        };
        self.log.push("—— 正在停止虚拟机 ——".to_owned());
        match p.kill() {
            Ok(()) => {
                self.status = "已停止（相当于直接断电）。".to_owned();
                self.status_bad = false;
                self.running_name = None;
                self.shutdown_since = None;
            }
            Err(e) => {
                self.status = format!("停止失败：{}", e);
                self.status_bad = true;
                self.proc = Some(p);
            }
        }
        self.force_save();
    }
}

impl eframe::App for QemuApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_process();
        self.autosave();

        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| self.toolbar(ui, ctx));

        egui::SidePanel::left("config")
            .resizable(true)
            .default_width(400.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.config_ui(ui));
            });

        egui::CentralPanel::default().show(ctx, |ui| self.output_ui(ui));

        self.disk_dialog(ctx);
        self.snap_dialog(ctx);
        self.rename_dialog(ctx);
        self.about_window(ctx);

        if self.proc.is_some() {
            ctx.request_repaint_after(Duration::from_millis(300));
        }
    }
}

impl QemuApp {
    // ───────────────────────── 顶部工具条 ─────────────────────────

    fn toolbar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let running = self.proc.is_some();

        ui.horizontal(|ui| {
            ui.heading("QemuEr");
            ui.add_space(10.0);

            if running {
                if ui.button("关机").clicked() {
                    self.shutdown_vm();
                }
                if ui.button("强制停止").clicked() {
                    self.stop_vm();
                }
            } else if ui.button("启动").clicked() {
                self.start_vm(ctx);
            }

            if ui.button("保存配置").clicked() {
                self.force_save();
                self.status = "配置已保存。".to_owned();
                self.status_bad = false;
            }
            if ui.button("检测 QEMU").clicked() {
                self.detect_qemu();
            }
            if ui.button("新建磁盘").clicked() {
                self.disk_dlg = Some(DiskCreate::for_vm(&self.cfg.name));
            }
            if ui.button("快照").clicked() {
                self.snap_open = true;
                self.snap_loaded = false;
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("关于").clicked() {
                    self.show_about = true;
                }
                if let Some(p) = &self.proc {
                    ui.label(
                        RichText::new(format!("运行中 {}", fmt_uptime(p.elapsed()))).weak(),
                    );
                } else {
                    ui.label(RichText::new("空闲").weak());
                }
            });
        });

        let color = if self.status_bad {
            Color32::from_rgb(224, 122, 95)
        } else {
            ui.visuals().weak_text_color()
        };
        ui.label(RichText::new(self.status.as_str()).small().color(color));
    }

    // ───────────────────────── 左侧配置 ─────────────────────────

    fn config_ui(&mut self, ui: &mut egui::Ui) {
        // ── 虚拟机列表 ──
        ui.label(RichText::new("虚拟机列表").strong());
        let mut switch_to: Option<usize> = None;
        egui::ScrollArea::vertical()
            .max_height(110.0)
            .show(ui, |ui| {
                for (i, vm) in self.vms.iter().enumerate() {
                    let running = self.running_name.as_deref() == Some(vm.name.as_str());
                    let label = if running {
                        format!("● {}（运行中）", vm.name)
                    } else {
                        format!("　{}", vm.name)
                    };
                    if ui
                        .add(egui::SelectableLabel::new(i == self.sel, label))
                        .clicked()
                    {
                        switch_to = Some(i);
                    }
                }
            });
        if let Some(i) = switch_to {
            self.switch_vm(i);
        }

        ui.horizontal(|ui| {
            if ui.button("➕ 新建").clicked() {
                self.add_vm(false);
            }
            if ui.button("⧉ 复制").clicked() {
                self.add_vm(true);
            }
            if ui.button("✏ 重命名").clicked() {
                self.rename_dlg = Some(self.cfg.name.clone());
            }
            if ui.button("🗑 删除").clicked() {
                self.delete_vm();
            }
        });

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(2.0);
        ui.label(RichText::new("虚拟机配置").strong());
        ui.add_space(4.0);

        egui::Grid::new("cfg_grid")
            .num_columns(2)
            .spacing([10.0, 8.0])
            .show(ui, |ui| {
                ui.label("名称");
                ui.add(egui::TextEdit::singleline(&mut self.cfg.name).desired_width(230.0));
                ui.end_row();

                ui.label("QEMU 程序");
                path_row(ui, &mut self.cfg.qemu_path, "QEMU 可执行文件", EXE_FILTERS);
                ui.end_row();

                ui.label("内存 (MB)");
                number(ui, &mut self.cfg.memory_mb, 128, 1_048_576, 64.0);
                ui.end_row();

                ui.label("CPU 核心");
                number(ui, &mut self.cfg.cores, 1, 256, 1.0);
                ui.end_row();

                ui.label("CPU 型号");
                combo(ui, "cpu_model", &mut self.cfg.cpu_model, CPU_MODELS, 190.0);
                ui.end_row();

                ui.label("机器类型");
                combo(ui, "machine", &mut self.cfg.machine, MACHINES, 190.0);
                ui.end_row();

                ui.label("加速器");
                combo(ui, "accel", &mut self.cfg.accel, ACCELS, 190.0);
                ui.end_row();

                ui.label("显卡");
                combo(ui, "vga", &mut self.cfg.vga, VGAS, 190.0);
                ui.end_row();

                ui.label("显示后端");
                combo(ui, "display", &mut self.cfg.display, DISPLAYS, 190.0);
                ui.end_row();

                ui.separator();
                ui.separator();
                ui.end_row();

                ui.label("磁盘镜像");
                path_row(ui, &mut self.cfg.disk, "磁盘镜像", DISK_FILTERS);
                ui.end_row();

                ui.label("磁盘总线");
                combo(ui, "disk_bus", &mut self.cfg.disk_bus, BUSES, 190.0);
                ui.end_row();

                ui.label("光盘 ISO");
                path_row(ui, &mut self.cfg.iso, "安装 ISO", ISO_FILTERS);
                ui.end_row();

                ui.label("启动顺序");
                ui.checkbox(&mut self.cfg.boot_cd_first, "优先从光盘启动");
                ui.end_row();

                ui.separator();
                ui.separator();
                ui.end_row();

                ui.label("网络");
                ui.checkbox(&mut self.cfg.network, "启用 user 模式 NAT");
                ui.end_row();

                ui.label("网卡型号");
                combo(ui, "net_model", &mut self.cfg.net_model, NETS, 190.0);
                ui.end_row();

                ui.label("其他");
                ui.checkbox(&mut self.cfg.usb_tablet, "USB 平板（鼠标跟手）");
                ui.end_row();

                ui.label("");
                ui.checkbox(&mut self.cfg.rtc_localtime, "RTC 用本地时间（Windows 需要）");
                ui.end_row();

                ui.label("");
                {
                    // MTTCG 只对 tcg 有意义：tcg 可勾选，其他加速器置灰
                    let tcg = self.cfg.accel.trim() == "tcg";
                    let tip = if tcg {
                        "TCG 多线程 MTTCG（thread=multi）"
                    } else {
                        "TCG 多线程 MTTCG（仅 tcg 加速器可用）"
                    };
                    ui.add_enabled(tcg, egui::Checkbox::new(&mut self.cfg.mttcg, tip));
                }
                ui.end_row();

                ui.label("固件 (可选)");
                path_row(ui, &mut self.cfg.bios, "固件文件", BIOS_FILTERS);
                ui.end_row();
            });

        ui.add_space(6.0);
        egui::CollapsingHeader::new("高级：额外命令行参数")
            .default_open(false)
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut self.cfg.extra_args)
                        .desired_rows(3)
                        .desired_width(f32::INFINITY)
                        .hint_text("-device usb-storage,drive=xxx"),
                );
                ui.label(
                    RichText::new("按空格分隔；带空格的参数用双引号包起来，会原样追加到 QEMU 参数末尾。")
                        .small()
                        .weak(),
                );
            });

        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "提示：磁盘总线 ide 最兼容（q35 / pc 都能用）；sata 走 AHCI；scsi 走 virtio-scsi。\
                 CPU 型号 host 只在 WHPX 下有效，选它会自动加 -accel whpx；拿不准就用 max。",
            )
            .small()
            .weak(),
        );
        ui.add_space(2.0);
        ui.label(
            RichText::new(
                "显卡：vga-gl 是 VirGL 3D 透传（自动加 gl=on，默认 sdl 窗口；Windows 官方构建的 gtk+gl \
                 在部分机器上起不来，能用时才选 gtk）。Linux 客机能真正用上 3D，\
                 Windows 客机没有 VirGL 驱动。",
            )
            .small()
            .weak(),
        );

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("打开配置文件目录").clicked() {
                reveal_config();
            }
            if ui.button("重置为默认").clicked() {
                let keep_path = self.cfg.qemu_path.clone();
                self.cfg = VmConfig::default();
                self.cfg.qemu_path = keep_path;
                self.status = "已重置为默认配置。".to_owned();
                self.status_bad = false;
                self.force_save();
            }
        });
    }

    // ───────────────────────── 右侧输出 ─────────────────────────

    fn output_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("运行输出").strong());
            if ui.small_button("清空").clicked() {
                self.log.clear();
            }
            if ui.small_button("复制命令").clicked() {
                let cmd = self.last_cmd.clone();
                ui.output_mut(|o| o.copied_text = cmd);
            }
        });

        ui.add_space(4.0);

        let preview = if self.last_cmd.is_empty() {
            "（还没启动过虚拟机）".to_owned()
        } else {
            self.last_cmd.clone()
        };
        ui.group(|ui| {
            ui.label(RichText::new("命令预览").small().weak());
            ui.monospace(preview);

            if self.cfg.display.trim() == "vnc" {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("VNC 地址：").small().strong());
                    ui.monospace("127.0.0.1:5900");
                    if ui.small_button("复制").clicked() {
                        ui.output_mut(|o| o.copied_text = "127.0.0.1:5900".to_owned());
                    }
                });
                ui.label(
                    RichText::new("用 VNC 客户端（TigerVNC / RealVNC 等）连接上面这个地址。")
                        .small()
                        .weak(),
                );
            }
        });

        ui.add_space(6.0);
        ui.separator();

        let height = ui.available_height();
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .max_height(height)
            .show(ui, |ui| {
                let lines = self.log.lines();
                if lines.is_empty() {
                    ui.weak("暂无输出。启动后 QEMU 的 stdout / stderr 会实时显示在这里。");
                } else {
                    for line in lines.iter() {
                        ui.monospace(line);
                    }
                }
            });
    }

    fn disk_dialog(&mut self, ctx: &egui::Context) {
        if self.disk_dlg.is_none() {
            return;
        }

        let qemu_img = qemu::find_qemu_img(&self.cfg.qemu_path).unwrap_or_default();
        let img_label = if qemu_img.is_empty() {
            "未找到（先在主界面确认 QEMU 程序路径）".to_owned()
        } else {
            qemu_img.clone()
        };
        let mut done: Option<Result<(), String>> = None;
        let mut cancel = false;

        if let Some(dlg) = self.disk_dlg.as_mut() {
            let mut open = true;
            egui::Window::new("新建磁盘镜像")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    egui::Grid::new("disk_new_grid")
                        .num_columns(2)
                        .spacing([10.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("保存路径");
                            ui.horizontal(|ui| {
                                let width = (ui.available_width() - 62.0).max(90.0);
                                ui.add(egui::TextEdit::singleline(&mut dlg.path).desired_width(width));
                                if ui.button("浏览").clicked() {
                                    if let Some(p) = rfd::FileDialog::new()
                                        .set_title("新建磁盘镜像")
                                        .set_file_name(format!("disk.{}", dlg.format))
                                        .save_file()
                                    {
                                        dlg.path = p.to_string_lossy().into_owned();
                                    }
                                }
                            });
                            ui.end_row();

                            ui.label("目录");
                            ui.horizontal(|ui| {
                                let dir = std::path::Path::new(&dlg.default_path)
                                    .parent()
                                    .map(|p| p.to_path_buf())
                                    .unwrap_or_default();
                                ui.label(
                                    RichText::new(dir.display().to_string()).small().weak(),
                                );
                                if ui.small_button("用虚拟机目录").clicked() {
                                    dlg.path = dlg.default_path.clone();
                                }
                            });
                            ui.end_row();

                            ui.label("格式");
                            combo(ui, "disk_new_format", &mut dlg.format, DISK_FORMATS, 140.0);
                            ui.end_row();

                            ui.label("大小 (GiB)");
                            number(ui, &mut dlg.gib, 1, 8192, 1.0);
                            ui.end_row();

                            ui.label("");
                            ui.add_enabled(
                                dlg.format == "qcow2",
                                egui::Checkbox::new(&mut dlg.prealloc, "预分配元数据（仅 qcow2）"),
                            );
                            ui.end_row();
                        });

                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("qemu-img：{}", img_label)).small().weak());

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("取消").clicked() {
                            cancel = true;
                        }
                        if ui.button("创建").clicked() {
                            if qemu_img.is_empty() {
                                done = Some(Err(
                                    "找不到 qemu-img：请先在主界面确认 QEMU 程序路径。".to_owned()
                                ));
                            } else {
                                done = Some(qemu::create_disk(
                                    &qemu_img,
                                    dlg.path.trim(),
                                    &dlg.format,
                                    dlg.gib,
                                    dlg.prealloc,
                                ));
                            }
                        }
                    });
                });
            if !open {
                cancel = true;
            }
        }

        if cancel {
            self.disk_dlg = None;
        }
        if let Some(result) = done {
            match result {
                Ok(()) => {
                    if let Some(dlg) = &self.disk_dlg {
                        self.cfg.disk = dlg.path.trim().to_owned();
                    }
                    self.disk_dlg = None;
                    self.status = "磁盘镜像已创建，并已填入磁盘镜像路径。".to_owned();
                    self.status_bad = false;
                    self.force_save();
                }
                Err(e) => {
                    self.status = e;
                    self.status_bad = true;
                }
            }
        }
    }

    fn snap_dialog(&mut self, ctx: &egui::Context) {
        if !self.snap_open {
            return;
        }

        let qemu_img = qemu::find_qemu_img(&self.cfg.qemu_path).unwrap_or_default();
        let disk = self.cfg.disk.trim().to_owned();
        let running = self.proc.is_some();
        let snaps = self.snap_list.clone();
        let mut name = std::mem::take(&mut self.snap_name);
        let mut action: Option<(&'static str, String)> = None;
        let mut create_clicked = false;
        let mut err: Option<String> = None;
        let ready = !running && !disk.is_empty() && qemu::is_qcow2(&disk) && !qemu_img.is_empty();

        let mut open = self.snap_open;
        egui::Window::new("快照管理")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                if running {
                    ui.label("虚拟机正在运行，不能操作快照。先停止或关机。");
                } else if disk.is_empty() {
                    ui.label("先在配置里选择磁盘镜像。");
                } else if !qemu::is_qcow2(&disk) {
                    ui.label("只有 qcow2 格式支持内部快照。");
                } else if qemu_img.is_empty() {
                    ui.label("找不到 qemu-img，请先确认 QEMU 程序路径。");
                } else {
                    egui::ScrollArea::vertical().max_height(190.0).show(ui, |ui| {
                        egui::Grid::new("snap_grid")
                            .num_columns(4)
                            .spacing([10.0, 5.0])
                            .show(ui, |ui| {
                                for s in &snaps {
                                    ui.monospace(format!("#{} {}", s.id, s.tag));
                                    ui.label(&s.vm_size);
                                    ui.label(&s.date);
                                    ui.horizontal(|ui| {
                                        if ui.small_button("回滚").clicked() {
                                            action = Some(("apply", s.tag.clone()));
                                        }
                                        if ui.small_button("删除").clicked() {
                                            action = Some(("delete", s.tag.clone()));
                                        }
                                    });
                                    ui.end_row();
                                }
                            });
                    });
                    if snaps.is_empty() {
                        ui.weak("还没有快照。");
                    }

                    ui.add_space(4.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label("新建快照：");
                        ui.add(
                            egui::TextEdit::singleline(&mut name)
                                .desired_width(170.0)
                                .hint_text("如 clean-system"),
                        );
                        if ui.button("创建").clicked() {
                            let t = name.trim();
                            if t.is_empty() || t.chars().any(char::is_whitespace) {
                                err = Some("快照名不能为空且不能包含空格。".to_owned());
                            } else {
                                create_clicked = true;
                            }
                        }
                    });
                }
            });
        self.snap_open = open;
        self.snap_name = name;

        // 打开（或刚变成可操作状态）时刷新列表
        if ready && !self.snap_loaded {
            match qemu::list_snapshots(&qemu_img, &disk) {
                Ok(list) => self.snap_list = list,
                Err(e) => {
                    self.status = e;
                    self.status_bad = true;
                }
            }
            self.snap_loaded = true;
        }

        if let Some(e) = err {
            self.status = e;
            self.status_bad = true;
        }

        let mut refresh = false;
        if let Some((kind, tag)) = action {
            let result = if kind == "apply" {
                qemu::snapshot_apply(&qemu_img, &disk, &tag)
            } else {
                qemu::snapshot_delete(&qemu_img, &disk, &tag)
            };
            match result {
                Ok(()) => {
                    self.status = format!(
                        "已{}快照「{}」。",
                        if kind == "apply" { "回滚到" } else { "删除" },
                        tag
                    );
                    self.status_bad = false;
                    refresh = true;
                }
                Err(e) => {
                    self.status = e;
                    self.status_bad = true;
                }
            }
        }
        if create_clicked {
            match qemu::snapshot_create(&qemu_img, &disk, self.snap_name.trim()) {
                Ok(()) => {
                    self.status = format!("已创建快照「{}」。", self.snap_name.trim());
                    self.status_bad = false;
                    self.snap_name.clear();
                    refresh = true;
                }
                Err(e) => {
                    self.status = e;
                    self.status_bad = true;
                }
            }
        }
        if refresh && ready {
            match qemu::list_snapshots(&qemu_img, &disk) {
                Ok(list) => self.snap_list = list,
                Err(e) => {
                    self.status = e;
                    self.status_bad = true;
                }
            }
        }
    }

    /// 重命名对话框：改完名字落盘时自动清理旧配置文件。
    fn rename_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut new_name) = self.rename_dlg.take() else {
            return;
        };

        let old_name = self.cfg.name.clone();
        let running_here = self.running_name.as_deref() == Some(old_name.as_str());
        let mut confirm = false;
        let mut cancel = false;
        let mut err: Option<String> = None;

        let mut open = true;
        egui::Window::new("重命名虚拟机")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                if running_here {
                    ui.label("这台虚拟机正在运行，先停止再重命名。");
                } else {
                    ui.horizontal(|ui| {
                        ui.label("新名称：");
                        ui.add(
                            egui::TextEdit::singleline(&mut new_name)
                                .desired_width(220.0)
                                .hint_text("不能为空、不能与其他虚拟机重名"),
                        );
                    });
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("确定").clicked() {
                        if running_here {
                            err = Some("运行中的虚拟机不能重命名。".to_owned());
                        } else {
                            confirm = true;
                        }
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            });

        // 点 X 或取消：直接关闭丢弃
        if !open || cancel {
            return;
        }

        if confirm {
            let name = new_name.trim().to_owned();
            if name.is_empty() {
                err = Some("名称不能为空。".to_owned());
            } else if name == old_name {
                // 没改，直接关
                return;
            } else if self.vms.iter().enumerate().any(|(i, v)| {
                i != self.sel && v.name.trim().eq_ignore_ascii_case(&name)
            }) {
                err = Some(format!("名称「{}」已被其他虚拟机占用。", name));
            } else {
                self.cfg.name = name.clone();
                self.commit_now();
                if self.status_bad {
                    // 落盘失败（比如保存出错），把名字改回去
                    self.cfg.name = old_name;
                } else {
                    self.status = format!("已重命名为「{}」。", name);
                    self.status_bad = false;
                    self.snap_loaded = false;
                    return;
                }
            }
            if let Some(e) = err {
                self.status = e;
                self.status_bad = true;
            }
            // 出错时把输入内容放回去，让用户改
            self.rename_dlg = Some(new_name);
        } else {
            // 确定没按但窗口还开着（比如点了别的）——放回原值
            self.rename_dlg = Some(new_name);
        }
    }

    fn about_window(&mut self, ctx: &egui::Context) {
        if !self.show_about {
            return;
        }
        let mut open = self.show_about;
        egui::Window::new("关于")
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(RichText::new("QemuEr 0.1.0").strong());
                ui.label("Rust + egui 写的 QEMU 前端：配置参数 → 启动 qemu-system-x86_64。");
                ui.separator();
                ui.label(format!("配置文件：{}", qemu::config_path().display()));
                ui.label("停止按钮相当于直接断电；正常关机请在客户机里关。");
            });
        self.show_about = open;
    }
}

// ───────────────────────── 小部件 ─────────────────────────

fn path_row(ui: &mut egui::Ui, value: &mut String, title: &str, filters: &[&str]) {
    ui.horizontal(|ui| {
        let width = (ui.available_width() - 62.0).max(90.0);
        ui.add(egui::TextEdit::singleline(value).desired_width(width));
        if ui.button("浏览").clicked() {
            let dialog = rfd::FileDialog::new()
                .set_title(format!("选择{}", title))
                .add_filter(title, filters);
            if let Some(path) = dialog.pick_file() {
                *value = path.to_string_lossy().into_owned();
            }
        }
    });
}

fn combo(ui: &mut egui::Ui, id: &str, value: &mut String, options: &[&str], width: f32) {
    egui::ComboBox::from_id_source(id)
        .width(width)
        .selected_text(value.clone())
        .show_ui(ui, |ui| {
            for opt in options {
                ui.selectable_value(value, (*opt).to_owned(), *opt);
            }
        });
}

fn number(ui: &mut egui::Ui, value: &mut u32, min: u32, max: u32, speed: f64) {
    let mut tmp = *value;
    ui.add(egui::DragValue::new(&mut tmp).speed(speed));
    *value = tmp.clamp(min, max);
}

fn fmt_uptime(d: Duration) -> String {
    let total = d.as_secs();
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

fn reveal_config() {
    let path = qemu::config_path();
    let dir = match path.parent() {
        Some(parent) => parent.to_path_buf(),
        None => path,
    };

    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(dir).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}
