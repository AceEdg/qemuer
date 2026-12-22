//! QEMU 相关：配置模型、命令行拼装、可执行文件探测、子进程与日志。

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub const ACCEL_AUTO: &str = "自动";
pub const DISPLAY_DEFAULT: &str = "默认";
pub const CPU_DEFAULT: &str = "默认";

const MAX_LOG_LINES: usize = 4000;

// ───────────────────────────── 配置模型 ─────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VmConfig {
    pub name: String,
    pub qemu_path: String,
    pub memory_mb: u32,
    pub cores: u32,
    pub cpu_model: String,
    pub machine: String,
    pub accel: String,
    pub vga: String,
    pub display: String,
    pub disk: String,
    pub disk_bus: String,
    pub iso: String,
    pub boot_cd_first: bool,
    pub network: bool,
    pub net_model: String,
    pub usb_tablet: bool,
    pub rtc_localtime: bool,
    /// 强制 TCG 多线程（-accel tcg,thread=multi）
    pub mttcg: bool,
    pub bios: String,
    pub extra_args: String,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            name: "Windows 虚拟机".to_owned(),
            qemu_path: String::new(),
            memory_mb: 4096,
            cores: 4,
            cpu_model: CPU_DEFAULT.to_owned(),
            machine: "q35".to_owned(),
            accel: ACCEL_AUTO.to_owned(),
            vga: "std".to_owned(),
            display: DISPLAY_DEFAULT.to_owned(),
            disk: String::new(),
            disk_bus: "ide".to_owned(),
            iso: String::new(),
            boot_cd_first: true,
            network: true,
            net_model: "e1000".to_owned(),
            usb_tablet: true,
            rtc_localtime: true,
            mttcg: true,
            bios: String::new(),
            extra_args: String::new(),
        }
    }
}

impl VmConfig {
    pub fn sanitize(&mut self) {
        self.memory_mb = self.memory_mb.clamp(128, 1_048_576);
        self.cores = self.cores.clamp(1, 256);
        if self.name.trim().is_empty() {
            self.name = "QEMU 虚拟机".to_owned();
        }
        // 旧配置里可能留着本机 QEMU 不支持的取值，统一收敛到安全值，
        // 否则会把 "-accel haxm / if=sata" 这种直接丢给 QEMU 报错。
        self.accel = pick(&self.accel, &["whpx", "tcg", "kvm", "hvf"], ACCEL_AUTO);
        self.machine = pick(&self.machine, &["q35", "pc"], "q35");
        self.disk_bus = pick(&self.disk_bus, &["ide", "sata", "virtio", "scsi"], "ide");
        self.vga = pick(
            &self.vga,
            &["std", "virtio", "vga-gl", "vmware", "qxl", "none"],
            "std",
        );
        self.net_model = pick(&self.net_model, &["e1000", "virtio", "rtl8139"], "e1000");
        self.display = pick(
            &self.display,
            &["gtk", "sdl", "none", "vnc"],
            DISPLAY_DEFAULT,
        );
        if self.cpu_model.trim().is_empty() {
            self.cpu_model = CPU_DEFAULT.to_owned();
        }
    }

    /// 拼出 qemu-system-x86_64 的完整参数（不含程序名本身）。
    pub fn build_args(&self) -> Vec<String> {
        let mut a: Vec<String> = Vec::new();

        if !self.name.trim().is_empty() {
            arg(&mut a, "-name", self.name.trim());
        }
        arg(&mut a, "-machine", self.machine.trim());

        let accel = self.accel.trim();
        let cpu_model = self.cpu_model.trim();

        // 加速器：显式选择 > host 需要 whpx；MTTCG 只在 tcg 下有意义
        let effective: Option<String> = if !accel.is_empty() && accel != ACCEL_AUTO {
            Some(accel.to_owned())
        } else if cpu_model == "host" {
            // -cpu host 只在 whpx/kvm 下有效，选了它就自动补上 whpx
            Some("whpx".to_owned())
        } else {
            None
        };

        match effective.as_deref() {
            Some("tcg") => {
                if self.mttcg {
                    arg(&mut a, "-accel", "tcg,thread=multi");
                } else {
                    arg(&mut a, "-accel", "tcg");
                }
            }
            Some(name) => arg(&mut a, "-accel", name),
            None => {}
        }

        if !cpu_model.is_empty() && cpu_model != CPU_DEFAULT {
            arg(&mut a, "-cpu", cpu_model);
        }

        arg(&mut a, "-smp", self.cores.to_string());
        arg(&mut a, "-m", format!("{}M", self.memory_mb));

        if !self.bios.trim().is_empty() {
            arg(&mut a, "-bios", self.bios.trim());
        }
        if self.rtc_localtime {
            arg(&mut a, "-rtc", "base=localtime");
        }

        // 显卡：vga-gl 用 VirGL 的 VGA 兼容设备（需要 gl=on 的显示后端）；
        // 显示选 none/vnc 时拿不到 GL，退回普通 virtio-vga
        let disp = self.display.trim();
        let gl_vga = self.vga.trim() == "vga-gl";
        let need_gl =
            gl_vga && (disp.is_empty() || disp == DISPLAY_DEFAULT || disp == "gtk" || disp == "sdl");

        if gl_vga {
            if need_gl {
                arg(&mut a, "-device", "virtio-vga-gl");
            } else {
                arg(&mut a, "-device", "virtio-vga");
            }
        } else {
            arg(&mut a, "-vga", self.vga.trim());
        }

        match disp {
            "" | DISPLAY_DEFAULT => {
                // Windows 官方构建下 gtk+gl 在部分机器上起不来，默认走 sdl
                if need_gl {
                    arg(&mut a, "-display", "sdl,gl=on");
                }
            }
            "vnc" => {
                arg(&mut a, "-display", "none");
                // 只绑回环，端口 = 5900 + 显示号(0)
                arg(&mut a, "-vnc", "127.0.0.1:0");
            }
            other => {
                if need_gl {
                    arg(&mut a, "-display", format!("{},gl=on", other));
                } else {
                    arg(&mut a, "-display", other);
                }
            }
        }

        // 硬盘：-drive 的 if= 只认 ide/virtio/scsi/sd/none，没有 sata，
        // 想要 SATA 得用 if=none + ide-hd 挂到 AHCI 上。
        if !self.disk.trim().is_empty() {
            let path = self.disk.trim();
            let mut base = format!("file={}", path);
            if let Some(fmt) = image_format(path) {
                base.push_str(",format=");
                base.push_str(fmt);
            }
            base.push_str(",cache=writeback");

            match self.disk_bus.trim() {
                "virtio" => arg(&mut a, "-drive", format!("{},if=virtio", base)),
                "sata" => {
                    arg(&mut a, "-drive", format!("{},if=none,id=hd0", base));
                    arg(&mut a, "-device", "ide-hd,drive=hd0");
                }
                "scsi" => {
                    arg(&mut a, "-drive", format!("{},if=none,id=hd0", base));
                    arg(&mut a, "-device", "virtio-scsi-pci,id=scsi0");
                    arg(&mut a, "-device", "scsi-hd,drive=hd0");
                }
                _ => arg(&mut a, "-drive", format!("{},if=ide", base)),
            }
        }

        // 光驱
        if !self.iso.trim().is_empty() {
            arg(
                &mut a,
                "-drive",
                format!("file={},media=cdrom,readonly=on", self.iso.trim()),
            );
        }

        // 启动顺序：d = 光驱，c = 硬盘
        arg(
            &mut a,
            "-boot",
            if self.boot_cd_first {
                "order=dc"
            } else {
                "order=cd"
            },
        );

        // 网络（user 模式 NAT，无需管理员权限）
        if self.network {
            arg(&mut a, "-netdev", "user,id=net0");
            let dev = match self.net_model.trim() {
                "virtio" => "virtio-net-pci",
                "rtl8139" => "rtl8139",
                _ => "e1000",
            };
            arg(&mut a, "-device", format!("{},netdev=net0", dev));
        }

        if self.usb_tablet {
            // usb-tablet 挂在 USB 总线上，得先有控制器；-usb 会建默认的那个
            a.push("-usb".to_owned());
            arg(&mut a, "-device", "usb-tablet");
        }

        for tok in tokenize(&self.extra_args) {
            a.push(tok);
        }

        a
    }
}

fn arg(args: &mut Vec<String>, key: &str, value: impl Into<String>) {
    args.push(key.to_owned());
    args.push(value.into());
}

/// 值在白名单里就保留，否则回落到 fallback。
fn pick(value: &str, allowed: &[&str], fallback: &str) -> String {
    let v = value.trim();
    if allowed.iter().any(|a| *a == v) {
        v.to_owned()
    } else {
        fallback.to_owned()
    }
}

/// 按扩展名给出 format=，识别不了就不写，让 QEMU 自己探测。
fn image_format(path: &str) -> Option<&'static str> {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "qcow2" | "qcow" => Some("qcow2"),
        "raw" | "img" => Some("raw"),
        "vmdk" => Some("vmdk"),
        "vdi" => Some("vdi"),
        "vhdx" => Some("vhdx"),
        "vpc" | "vhd" => Some("vpc"),
        _ => None,
    }
}

/// 把额外参数按空格切开，支持 " 和 ' 包裹整段。
fn tokenize(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut pending = false;

    for ch in s.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                    pending = true;
                } else if ch.is_whitespace() {
                    if pending || !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                        pending = false;
                    }
                } else {
                    cur.push(ch);
                    pending = true;
                }
            }
        }
    }
    if pending || !cur.is_empty() {
        out.push(cur);
    }
    out
}

// ───────────────────────────── 命令预览 ─────────────────────────────

pub fn format_cmdline(exe: &str, args: &[String]) -> String {
    let mut s = quote_arg(exe);
    for a in args {
        s.push(' ');
        s.push_str(&quote_arg(a));
    }
    s
}

fn quote_arg(s: &str) -> String {
    if s.is_empty() || s.chars().any(|c| c.is_whitespace() || c == '"') {
        format!("\"{}\"", s.replace('"', "\\\""))
    } else {
        s.to_owned()
    }
}

// ───────────────────────── QEMU 可执行文件探测 ─────────────────────────

const EXE_NAMES: &[&str] = &[
    "qemu-system-x86_64.exe",
    "qemu-system-x86_64w.exe",
    "qemu-system-x86_64",
];

/// 在 PATH 和常见安装目录里找 qemu-system-x86_64。
pub fn find_qemu() -> Option<String> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in EXE_NAMES {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate.to_string_lossy().into_owned());
                }
            }
        }
    }

    let fixed = [
        r"C:\Program Files\qemu\qemu-system-x86_64.exe",
        r"C:\Program Files\qemu\qemu-system-x86_64w.exe",
        r"C:\Program Files (x86)\qemu\qemu-system-x86_64.exe",
        r"C:\qemu\qemu-system-x86_64.exe",
    ];
    for c in fixed {
        if Path::new(c).is_file() {
            return Some(c.to_owned());
        }
    }
    None
}

/// 允许只写 "qemu-system-x86_64"，此时从 PATH 里解析成绝对路径。
pub fn resolve_exe(exe: &str) -> Option<PathBuf> {
    let exe = exe.trim();
    if exe.is_empty() {
        return None;
    }
    let direct = PathBuf::from(exe);
    if direct.is_file() {
        return Some(direct);
    }
    if direct.components().count() > 1 {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let with_ext = dir.join(format!("{}.exe", exe));
            if with_ext.is_file() {
                return Some(with_ext);
            }
        }
    }
    None
}

// ───────────────────────────── 配置文件 ─────────────────────────────

pub fn config_path() -> PathBuf {
    data_dir().join("vm.json")
}

/// 数据目录：%APPDATA%\QemuEr（旧版是 %APPDATA%\qemu-gui）
fn data_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    base.join("QemuEr")
}

fn legacy_data_dir() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    let old = base.join("qemu-gui");
    old.is_dir().then_some(old)
}

pub fn load_config() -> Option<VmConfig> {
    let new_path = config_path();
    if new_path.exists() {
        return load_config_from(&new_path);
    }
    // 旧版单配置迁移
    if let Some(old) = legacy_data_dir() {
        let p = old.join("vm.json");
        if p.exists() {
            return load_config_from(&p);
        }
    }
    None
}

pub fn load_config_from(path: &Path) -> Option<VmConfig> {
    let text = std::fs::read_to_string(path).ok()?;
    // 记事本之类保存的 UTF-8 会带 BOM，serde_json 不认，先剥掉
    let text = text.trim_start_matches('\u{feff}');
    serde_json::from_str(text).ok()
}

// ───────────────────────────── 日志缓冲 ─────────────────────────────

#[derive(Clone)]
pub struct LogHandle {
    lines: Arc<Mutex<VecDeque<String>>>,
}

impl Default for LogHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl LogHandle {
    pub fn new() -> Self {
        Self {
            lines: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    pub fn push(&self, line: impl Into<String>) {
        let mut lines = self.lines();
        lines.push_back(line.into());
        while lines.len() > MAX_LOG_LINES {
            lines.pop_front();
        }
    }

    pub fn clear(&self) {
        self.lines().clear();
    }

    pub fn lines(&self) -> MutexGuard<'_, VecDeque<String>> {
        self.lines.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn pump<R: Read + Send + 'static>(reader: R, log: LogHandle, ctx: egui::Context) {
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            log.push(line);
            ctx.request_repaint();
        }
    });
}

/// 找 qemu-img：优先和所选 qemu-system 同目录，其次 PATH。
pub fn find_qemu_img(qemu_path: &str) -> Option<String> {
    let names = ["qemu-img.exe", "qemu-img"];
    if let Some(dir) = Path::new(qemu_path.trim()).parent() {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate.to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

/// qemu-img create；成功返回 Ok，失败带 QEMU 的原始报错。
pub fn create_disk(
    qemu_img: &str,
    path: &str,
    format: &str,
    gib: u32,
    prealloc: bool,
) -> Result<(), String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("请先填写磁盘镜像的保存路径。".to_owned());
    }
    if Path::new(path).exists() {
        return Err(format!("目标文件已存在，换个名字或先删掉它：{}", path));
    }
    // 顺带把虚拟机目录建出来
    if let Some(parent) = Path::new(path).parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Err(format!("创建目录失败（{}）：{}", parent.display(), e));
        }
    }

    let mut cmd = Command::new(qemu_img);
    cmd.arg("create").arg("-f").arg(format);
    if prealloc && format == "qcow2" {
        // Windows 版 qemu-img 不支持 full / falloc，metadata 可用（实测）
        cmd.arg("-o").arg("preallocation=metadata");
    }
    cmd.arg(path).arg(format!("{}G", gib));

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd
        .output()
        .map_err(|e| format!("执行 qemu-img 失败：{}", e))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "qemu-img 创建失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

// ───────────────────────── 多虚拟机配置存储 ─────────────────────────

/// VM 名 → 安全名（保留字母数字/汉字/空格/-_.，其余转下划线），用作文件名/目录名
pub fn sanitize_vm_name(name: &str) -> String {
    let safe: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.trim();
    if safe.is_empty() {
        "vm".to_owned()
    } else {
        safe.to_owned()
    }
}

/// 每台虚拟机的默认磁盘目录：<文档>\QemuEr\vms\<VM 名>\
pub fn vm_disk_dir(vm_name: &str) -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from)?;
    Some(
        home.join("Documents")
            .join("QemuEr")
            .join("vms")
            .join(sanitize_vm_name(vm_name)),
    )
}

/// 每台虚拟机一个 JSON 文件，放在 <配置目录>\vms\ 下。
pub struct VmStore {
    dir: PathBuf,
}

impl Default for VmStore {
    fn default() -> Self {
        Self::new()
    }
}

impl VmStore {
    pub fn new() -> Self {
        let dir = data_dir().join("vms");
        migrate_legacy_vms(&dir);
        Self { dir }
    }

    #[cfg(test)]
    pub fn with_dir(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// VM 名 → 安全文件名（保留字母数字/汉字/空格/-_.，其余转下划线）
    fn file_for(name: &str) -> String {
        format!("{}.json", sanitize_vm_name(name))
    }

    pub fn load_all(&self) -> Vec<VmConfig> {
        let mut vms = Vec::new();
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return vms;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Some(cfg) = load_config_from(&path) {
                    vms.push(cfg);
                }
            }
        }
        vms.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        vms
    }

    /// 保存一台 VM；名字变了就删旧文件（除非旧文件名被别的 VM 占用）。
    pub fn save(
        &self,
        cfg: &VmConfig,
        prev_name: &str,
        all_names: &[String],
    ) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let prev = Self::file_for(prev_name);
        let cur = Self::file_for(&cfg.name);
        if prev != cur {
            let taken = all_names
                .iter()
                .any(|n| Self::file_for(n) == prev && n.trim() != cfg.name.trim());
            if !taken {
                let _ = std::fs::remove_file(self.dir.join(&prev));
            }
        }
        let text = serde_json::to_string_pretty(cfg)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        std::fs::write(self.dir.join(cur), text)
    }

    pub fn delete(&self, name: &str) -> std::io::Result<()> {
        std::fs::remove_file(self.dir.join(Self::file_for(name)))
    }
}

/// 改名 QemuEr 后，把旧 %APPDATA%\qemu-gui\vms\ 里的配置复制过来。
fn migrate_legacy_vms(dir: &Path) {
    if dir.is_dir() {
        return;
    }
    let Some(old) = legacy_data_dir() else {
        return;
    };
    let old_vms = old.join("vms");
    let Ok(rd) = std::fs::read_dir(&old_vms) else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            if let Some(name) = path.file_name() {
                let _ = std::fs::copy(&path, dir.join(name));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        // 别用系统 %TEMP%（沙箱/权限问题），放工程 target 下
        let d = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("target")
            .join("test-tmp")
            .join(tag);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn save_load_rename_delete() {
        let store = VmStore::with_dir(temp_dir("store"));

        let mut a = VmConfig::default();
        a.name = "虚拟机 A".to_owned();
        let mut b = VmConfig::default();
        b.name = "vm-b".to_owned();
        b.memory_mb = 2048;

        store.save(&a, "", &[]).unwrap();
        store.save(&b, "", &[]).unwrap();

        let loaded = store.load_all();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].name, "vm-b");
        assert_eq!(loaded[1].name, "虚拟机 A");

        // 重命名 A → C：旧文件应消失
        // （应用的真实调用顺序：先把列表里的名字更新成新名，再 save）
        let names: Vec<String> = vec!["vm-b".to_owned(), "虚拟机 C".to_owned()];
        a.name = "虚拟机 C".to_owned();
        store.save(&a, "虚拟机 A", &names).unwrap();
        let loaded = store.load_all();
        assert_eq!(loaded.len(), 2);
        assert!(loaded.iter().any(|v| v.name == "虚拟机 C"));
        assert!(!store.dir.join("虚拟机 A.json").exists());
        assert!(store.dir.join("虚拟机 C.json").exists());

        // 删除
        store.delete("vm-b").unwrap();
        let loaded = store.load_all();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "虚拟机 C");

        let _ = std::fs::remove_dir_all(&store.dir);
    }

    #[test]
    fn sanitize_filename() {
        assert_eq!(VmStore::file_for("a/b\\c:d"), "a_b_c_d.json");
        assert_eq!(VmStore::file_for("  "), "vm.json");
        assert_eq!(VmStore::file_for("Windows 11"), "Windows 11.json");
    }

    #[test]
    fn parse_snapshot_list() {
        let text = "\
Snapshot list:
ID        TAG               VM SIZE                DATE       VM CLOCK
1         clean             0.5G 2026-12-22 21:30:00   00:00:15.123
2         before-update     -     2026-12-22 22:00:00   00:00:00.000
";
        let snaps = parse_snapshots(text);
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].tag, "clean");
        assert_eq!(snaps[0].vm_size, "0.5G");
        assert_eq!(snaps[0].date, "2026-12-22 21:30:00");
        assert_eq!(snaps[1].id, "2");
        assert_eq!(snaps[1].vm_size, "-");

        // 空列表 / 乱文本
        assert!(parse_snapshots("Snapshot list:\nID TAG ...\n").is_empty());
        assert!(parse_snapshots("").is_empty());
    }
}

// ───────────────────────── 快照（qemu-img snapshot）─────────────────────────

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub id: String,
    pub tag: String,
    pub vm_size: String,
    pub date: String,
}

/// 磁盘是不是 qcow2（只有 qcow2 支持内部快照）
pub fn is_qcow2(path: &str) -> bool {
    image_format(path) == Some("qcow2")
}

fn run_qemu_img_capture(qemu_img: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(qemu_img);
    cmd.args(args);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd
        .output()
        .map_err(|e| format!("执行 qemu-img 失败：{}", e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "qemu-img 失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// 解析 `qemu-img snapshot -l` 的文本输出。
fn parse_snapshots(text: &str) -> Vec<Snapshot> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("Snapshot list") || t.starts_with("ID") {
            continue;
        }
        let tok: Vec<&str> = t.split_whitespace().collect();
        // ID TAG VM_SIZE DATE TIME CLOCK
        if tok.len() < 5 || tok[0].parse::<u32>().is_err() {
            continue;
        }
        out.push(Snapshot {
            id: tok[0].to_owned(),
            tag: tok[1].to_owned(),
            vm_size: tok[2].to_owned(),
            date: format!("{} {}", tok[3], tok[4]),
        });
    }
    out
}

pub fn list_snapshots(qemu_img: &str, disk: &str) -> Result<Vec<Snapshot>, String> {
    let out = run_qemu_img_capture(qemu_img, &["snapshot", "-l", disk])?;
    Ok(parse_snapshots(&out))
}

fn snapshot_cmd(qemu_img: &str, flag: &str, tag: &str, disk: &str) -> Result<(), String> {
    let tag = tag.trim();
    if tag.is_empty() || tag.chars().any(char::is_whitespace) {
        return Err("快照名不能为空且不能包含空格。".to_owned());
    }
    run_qemu_img_capture(qemu_img, &["snapshot", flag, tag, disk]).map(|_| ())
}

pub fn snapshot_create(qemu_img: &str, disk: &str, tag: &str) -> Result<(), String> {
    snapshot_cmd(qemu_img, "-c", tag, disk)
}

pub fn snapshot_apply(qemu_img: &str, disk: &str, tag: &str) -> Result<(), String> {
    snapshot_cmd(qemu_img, "-a", tag, disk)
}

pub fn snapshot_delete(qemu_img: &str, disk: &str, tag: &str) -> Result<(), String> {
    snapshot_cmd(qemu_img, "-d", tag, disk)
}

// ───────────────────────────── 子进程 ─────────────────────────────

pub struct VmProcess {
    child: Child,
    pub pid: u32,
    started: Instant,
    /// QMP 监听端口（优雅关机用）
    pub qmp_port: Option<u16>,
}

impl VmProcess {
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// None = 还在跑；Some(code) = 已退出。
    pub fn try_finished(&mut self) -> Option<Option<i32>> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.code()),
            Ok(None) => None,
            Err(_) => Some(None),
        }
    }

    pub fn kill(&mut self) -> std::io::Result<()> {
        self.child.kill()?;
        let _ = self.child.wait();
        Ok(())
    }
}

pub fn spawn(
    exe: &str,
    args: &[String],
    log: &LogHandle,
    ctx: egui::Context,
) -> std::io::Result<VmProcess> {
    let program = resolve_exe(exe).unwrap_or_else(|| PathBuf::from(exe));

    let mut cmd = Command::new(&program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // 挂一个 QMP 端口，优雅关机用
    let qmp_port = alloc_port();
    if let Some(port) = qmp_port {
        cmd.arg("-qmp")
            .arg(format!("tcp:127.0.0.1:{},server,nowait", port));
    }

    // 不要把 QEMU 的控制台窗口弹出来（它自己的显示窗口不受影响）
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn()?;
    let pid = child.id();

    if let Some(out) = child.stdout.take() {
        pump(out, log.clone(), ctx.clone());
    }
    if let Some(err) = child.stderr.take() {
        pump(err, log.clone(), ctx);
    }

    Ok(VmProcess {
        child,
        pid,
        started: Instant::now(),
        qmp_port,
    })
}

// ───────────────────────────── QMP ─────────────────────────────

/// 找一个空闲 TCP 端口（先占后放，有小概率竞态，够用）。
pub fn alloc_port() -> Option<u16> {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .ok()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
}

/// 连接 QMP、完成握手、执行一条命令，返回应答文本。
/// 最后一步读应答时连接被对端关掉（比如执行 quit）不算失败。
pub fn qmp_command(port: u16, execute: &str, args: Option<&str>) -> Result<String, String> {
    let addr = format!("127.0.0.1:{}", port);
    let mut stream = TcpStream::connect(&addr)
        .map_err(|e| format!("连不上 QMP（{}）：{}", addr, e))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut line = String::new();

    // 1. 问候
    reader
        .read_line(&mut line)
        .map_err(|e| format!("读 QMP 问候失败：{}", e))?;
    if line.trim().is_empty() {
        return Err("QMP 没有返回问候信息".to_owned());
    }

    let send = |s: &mut TcpStream, text: &str| -> Result<(), String> {
        s.write_all(text.as_bytes())
            .map_err(|e| format!("写 QMP 失败：{}", e))
    };

    // 2. 握手
    send(&mut stream, "{\"execute\":\"qmp_capabilities\"}\n")?;
    line.clear();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("读 QMP 应答失败：{}", e))?;

    // 3. 命令
    let cmd = match args {
        Some(a) => format!("{{\"execute\":\"{}\",\"arguments\":{}}}\n", execute, a),
        None => format!("{{\"execute\":\"{}\"}}\n", execute),
    };
    send(&mut stream, &cmd)?;
    line.clear();
    match reader.read_line(&mut line) {
        Ok(0) | Err(_) => Ok("(无响应，连接已关闭)".to_owned()),
        Ok(_) => Ok(line.trim().to_owned()),
    }
}

/// 优雅关机：给客户机发 ACPI 关机事件，由客户机自己走正常关机流程。
pub fn qmp_powerdown(port: u16) -> Result<(), String> {
    let resp = qmp_command(port, "system_powerdown", None)?;
    if resp.contains("\"error\"") {
        Err(format!("QMP 返回错误：{}", resp))
    } else {
        Ok(())
    }
}
