// QEMU 图形管理器 —— Rust + egui 前端
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod fonts;
mod qemu;

fn main() -> eframe::Result<()> {
    if let Some(code) = print_args_mode() {
        std::process::exit(code);
    }
    if let Some(code) = create_disk_mode() {
        std::process::exit(code);
    }
    if let Some(code) = qmp_mode() {
        std::process::exit(code);
    }
    if let Some(code) = snap_mode() {
        std::process::exit(code);
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1000.0, 700.0])
            .with_min_inner_size([820.0, 560.0])
            .with_title("QEMU 图形管理器"),
        ..Default::default()
    };

    eframe::run_native(
        "QEMU 图形管理器",
        options,
        Box::new(|cc| {
            fonts::install_cjk(&cc.egui_ctx);
            Box::new(app::QemuApp::new())
        }),
    )
}

/// `qemu-gui.exe --print-args [--config <file>]`
/// 只打印将要执行的完整命令行然后退出，用来排查参数问题（需要用 console 版，即 debug 构建）。
fn print_args_mode() -> Option<i32> {
    let argv: Vec<String> = std::env::args().collect();
    if !argv.iter().any(|a| a == "--print-args") {
        return None;
    }

    let mut cfg = match argv.iter().position(|a| a == "--config") {
        Some(i) => argv
            .get(i + 1)
            .and_then(|p| qemu::load_config_from(std::path::Path::new(p))),
        None => qemu::load_config(),
    }
    .unwrap_or_default();

    if cfg.qemu_path.trim().is_empty() {
        cfg.qemu_path = qemu::find_qemu().unwrap_or_else(|| "qemu-system-x86_64".to_owned());
    }
    cfg.sanitize();

    let args = cfg.build_args();
    println!("{}", qemu::format_cmdline(&cfg.qemu_path, &args));
    Some(0)
}

/// `qemu-gui.exe --create-disk <路径> [--size <GiB>] [--format qcow2|raw] [--prealloc] [--qemu <路径>]`
/// 命令行创建磁盘镜像，成功 exit 0，失败 exit 1 并打印原因。
fn create_disk_mode() -> Option<i32> {
    let argv: Vec<String> = std::env::args().collect();
    let pos = argv.iter().position(|a| a == "--create-disk")?;
    let get = |key: &str| {
        argv.iter()
            .position(|a| a == key)
            .and_then(|i| argv.get(i + 1))
            .cloned()
    };

    let path = match argv.get(pos + 1) {
        Some(p) if !p.starts_with("--") => p.clone(),
        _ => {
            eprintln!("用法: --create-disk <路径> [--size GiB] [--format qcow2|raw] [--prealloc] [--qemu 程序路径]");
            return Some(2);
        }
    };
    let size: u32 = get("--size").and_then(|s| s.parse().ok()).unwrap_or(64);
    let format = get("--format").unwrap_or_else(|| "qcow2".to_owned());
    let prealloc = argv.iter().any(|a| a == "--prealloc");

    let qemu_ref = get("--qemu").unwrap_or_default();
    let qemu_img = qemu::find_qemu_img(&qemu_ref).unwrap_or_default();
    if qemu_img.is_empty() {
        eprintln!("找不到 qemu-img，请用 --qemu 指定 qemu-system 的路径");
        return Some(1);
    }

    match qemu::create_disk(&qemu_img, &path, &format, size, prealloc) {
        Ok(()) => {
            println!("OK: {}", path);
            Some(0)
        }
        Err(e) => {
            eprintln!("{}", e);
            Some(1)
        }
    }
}

/// `qemu-gui.exe --qmp <端口> <命令>`：向 QMP 执行一条命令（测试/调试用）。
/// 例：--qmp 4444 query-status
fn qmp_mode() -> Option<i32> {
    let argv: Vec<String> = std::env::args().collect();
    let pos = argv.iter().position(|a| a == "--qmp")?;
    let port: u16 = match argv.get(pos + 1).and_then(|s| s.parse().ok()) {
        Some(p) => p,
        None => {
            eprintln!("用法: --qmp <端口> <命令>   例如 --qmp 4444 query-status");
            return Some(2);
        }
    };
    let command = argv
        .get(pos + 2)
        .map(|s| s.as_str())
        .unwrap_or("query-status");

    match qemu::qmp_command(port, command, None) {
        Ok(resp) => {
            println!("{}", resp);
            if resp.contains("\"error\"") {
                Some(1)
            } else {
                Some(0)
            }
        }
        Err(e) => {
            eprintln!("{}", e);
            Some(1)
        }
    }
}

/// `qemu-gui.exe --snap <磁盘> <list|create|apply|delete> [快照名]`：快照操作的命令行入口。
fn snap_mode() -> Option<i32> {
    let argv: Vec<String> = std::env::args().collect();
    let pos = argv.iter().position(|a| a == "--snap")?;
    let get = |key: &str| {
        argv.iter()
            .position(|a| a == key)
            .and_then(|i| argv.get(i + 1))
            .cloned()
    };

    let disk = match argv.get(pos + 1) {
        Some(p) if !p.starts_with("--") => p.clone(),
        _ => {
            eprintln!("用法: --snap <磁盘> <list|create|apply|delete> [快照名] [--qemu 程序路径]");
            return Some(2);
        }
    };
    let action = match argv.get(pos + 2) {
        Some(a) => a.as_str(),
        None => {
            eprintln!("缺少操作：list | create | apply | delete");
            return Some(2);
        }
    };
    let tag = argv
        .get(pos + 3)
        .filter(|s| !s.starts_with("--"))
        .cloned()
        .unwrap_or_default();

    let qemu_ref = get("--qemu").unwrap_or_default();
    let qemu_img = qemu::find_qemu_img(&qemu_ref).unwrap_or_default();
    if qemu_img.is_empty() {
        eprintln!("找不到 qemu-img，请用 --qemu 指定 qemu-system 的路径");
        return Some(1);
    }

    let result = match action {
        "list" => qemu::list_snapshots(&qemu_img, &disk).map(|list| {
            if list.is_empty() {
                println!("（没有快照）");
            }
            for s in list {
                println!("#{} {}\t{}\t{}", s.id, s.tag, s.vm_size, s.date);
            }
        }),
        "create" => qemu::snapshot_create(&qemu_img, &disk, &tag),
        "apply" => qemu::snapshot_apply(&qemu_img, &disk, &tag),
        "delete" => qemu::snapshot_delete(&qemu_img, &disk, &tag),
        _ => {
            eprintln!("未知操作：{}（可用 list | create | apply | delete）", action);
            return Some(2);
        }
    };

    match result {
        Ok(()) => Some(0),
        Err(e) => {
            eprintln!("{}", e);
            Some(1)
        }
    }
}
