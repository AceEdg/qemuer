//! egui 自带字体没有中文字形，这里从系统里找一个 CJK 字体装进去。
//! 找不到就退回默认字体（中文会显示成方块），但程序不会崩。

use egui::{FontData, FontDefinitions, FontFamily};

/// 优先用单文件 TTF/OTF（解析最稳），TTC 放后面。
const CANDIDATES: &[&str] = &[
    r"C:\Windows\Fonts\Deng.ttf",
    r"C:\Windows\Fonts\simhei.ttf",
    r"C:\Windows\Fonts\msyh.ttf",
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\simsun.ttc",
    r"C:\Windows\Fonts\msyhl.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    "/System/Library/Fonts/PingFang.ttc",
];

const FONT_NAME: &str = "cjk";

pub fn install_cjk(ctx: &egui::Context) {
    let Some(bytes) = CANDIDATES
        .iter()
        .filter_map(|p| std::fs::read(p).ok())
        .find(|b| b.len() > 4096)
    else {
        return;
    };

    let mut fonts = FontDefinitions::default();
    fonts
        .font_data
        .insert(FONT_NAME.to_owned(), FontData::from_owned(bytes));

    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, FONT_NAME.to_owned());

    // 等宽族里放最后，作为日志中中文的兜底
    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .push(FONT_NAME.to_owned());

    ctx.set_fonts(fonts);
}
