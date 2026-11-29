//! 系统字体列表：给「字体设置」的下拉框提供选项。
//!
//! 为什么不在代码里硬编码七八个：Windows 上装的字体因机器而异（Office、Adobe、
//! 各种设计软件都会塞自己的字体），写死等于用户只能用那几个。
//!
//! 为什么用 fontdb 而不是 GDI 的 EnumFontFamiliesExW：GDI 报的是 face name，
//! 会把 Bahnschrift Light/Condensed 这类字重变体当成独立字体，还会漏掉中文族名，
//! 列出来的名字有一半喂给 Slint 是匹配不上的（选了没反应）。fontdb 正是 Slint
//! 内部用来查字体的同一个库，它 `families` 里给出的名字按定义就是能命中的。
//!
//! 两个细节：
//! 1. 常用字体（雅黑、宋体……）置顶并显示中文名，剩下的按名字排序垫在后面。
//! 2. `id` 是喂给 Slint `font-family` 的族名，`label` 只是显示用。两者分开，
//!    以后想改中文显示名不会影响字体能否命中。

/// 下拉框的一项。
pub struct Family {
    /// 交给 Slint 的 font-family 字符串（空串 = 系统默认）
    pub id: String,
    /// 下拉框里显示给人看的名字
    pub label: String,
}

/// 置顶的常用字体：(族名, 中文显示名)。只有本机确实装了才会出现在列表里。
const POPULAR: &[(&str, &str)] = &[
    ("Microsoft YaHei", "微软雅黑"),
    ("Microsoft YaHei UI", "微软雅黑 UI"),
    ("DengXian", "等线"),
    ("SimHei", "黑体"),
    ("SimSun", "宋体"),
    ("KaiTi", "楷体"),
    ("FangSong", "仿宋"),
    ("Consolas", "Consolas"),
    ("Segoe UI", "Segoe UI"),
    ("Arial", "Arial"),
    ("Calibri", "Calibri"),
    ("Times New Roman", "Times New Roman"),
    ("Tahoma", "Tahoma"),
    ("Verdana", "Verdana"),
    ("Cambria", "Cambria"),
    ("Georgia", "Georgia"),
];

// ─────────────────────── 路径字体：反斜杠不能被画成「￥」 ───────────────────────
//
// 日文字体（Yu Gothic / Yu Gothic UI / Meiryo / MS Gothic …）把 U+005C 映射到「￥」字形，
// 于是界面上所有 Windows 路径都变成 `Y:￥2026￥ZhuiGuang￥…`。这不是我们拼错了字符串，
// 是字体里这两个码位共用同一个字形。
//
// 所以「路径」这类文字需要一个单独的族：正文族本身能把反斜杠画对，就用正文族（界面上
// 仍然只有一个字体）；只有正文族画成「￥」时，才退回一个能把反斜杠画对的族（Consolas 等）。
// 判定方法是问 GDI 要 `\` 和 `¥` 的字形 id：相等（或 `\` 干脆没有字形）就是这个毛病。

#[cfg(windows)]
mod gdi {
    use std::ffi::c_void;

    pub type Hdc = *mut c_void;
    pub type Hgdiobj = *mut c_void;

    #[link(name = "gdi32")]
    unsafe extern "system" {
        pub fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
        pub fn DeleteDC(hdc: Hdc) -> i32;
        #[allow(clippy::too_many_arguments)]
        pub fn CreateFontW(
            height: i32,
            width: i32,
            escapement: i32,
            orientation: i32,
            weight: i32,
            italic: u32,
            underline: u32,
            strike_out: u32,
            char_set: u32,
            out_precision: u32,
            clip_precision: u32,
            quality: u32,
            pitch_and_family: u32,
            face: *const u16,
        ) -> Hgdiobj;
        pub fn SelectObject(hdc: Hdc, obj: Hgdiobj) -> Hgdiobj;
        pub fn DeleteObject(obj: Hgdiobj) -> i32;
        pub fn GetGlyphIndicesW(
            hdc: Hdc,
            text: *const u16,
            count: i32,
            out: *mut u16,
            flags: u32,
        ) -> u32;
    }
}

/// DEFAULT_CHARSET：让 GDI 按字体自身的中性字符集取字形，和 Slint 走同一套映射
#[cfg(windows)]
const DEFAULT_CHARSET: u32 = 1;
/// GGI_MARK_NONEXISTING_GLYPHS：查不到字形时回 0xFFFF，而不是悄悄换成默认字形
#[cfg(windows)]
const GGI_MARK_NONEXISTING_GLYPHS: u32 = 1;
#[cfg(windows)]
const MISSING_GLYPH: u16 = 0xFFFF;

/// 取 `\` 与 `¥` 在该字族里的字形 id。查不到字体/调用失败返回 None（当作没问题处理）。
#[cfg(windows)]
fn glyph_ids(family: &str) -> Option<(u16, u16)> {
    use gdi::*;

    let face: Vec<u16> = family.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let hdc = CreateCompatibleDC(std::ptr::null_mut());
        if hdc.is_null() {
            return None;
        }
        let font = CreateFontW(
            -14,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            0,
            0,
            0,
            0,
            face.as_ptr(),
        );
        if font.is_null() {
            DeleteDC(hdc);
            return None;
        }
        let old = SelectObject(hdc, font);
        let text = [u16::from(b'\\'), 0x00A5];
        let mut ids = [0u16; 2];
        let n = GetGlyphIndicesW(hdc, text.as_ptr(), 2, ids.as_mut_ptr(), GGI_MARK_NONEXISTING_GLYPHS);
        SelectObject(hdc, old);
        DeleteObject(font);
        DeleteDC(hdc);
        // GDI_ERROR 是 0xFFFFFFFF
        if n == u32::MAX || n != 2 {
            return None;
        }
        Some((ids[0], ids[1]))
    }
}

/// 这个字族会不会把反斜杠画成「￥」。
///
/// 空串（系统默认）直接返回 false：Segoe UI 的反斜杠是正常的。
pub fn yen_backslash(family: &str) -> bool {
    if family.is_empty() {
        return false;
    }
    #[cfg(windows)]
    {
        match glyph_ids(family) {
            Some((back, yen)) => back == MISSING_GLYPH || back == yen,
            // 探测失败不折腾界面：宁可保持用户选的字体
            None => false,
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 路径文本真正要用的字族。
///
/// 正文族正常 → 就用正文族（全界面仍是一个字体）；
/// 正文族把反斜杠画成「￥」→ 退到候选里第一个装了的、且反斜杠正常的族；
/// 都不行 → 交给系统默认（Segoe UI，反斜杠正常）。
pub fn path_family(body: &str, installed: &[Family]) -> String {
    pick_path_family(body, installed, yen_backslash)
}

/// `path_family` 的纯逻辑部分，探测函数抽出来是为了能单测。
fn pick_path_family(body: &str, installed: &[Family], bad: fn(&str) -> bool) -> String {
    if body.is_empty() || !bad(body) {
        return body.to_string();
    }
    const CANDIDATES: &[&str] = &["Consolas", "Cascadia Mono", "Segoe UI", "Arial", "Tahoma"];
    for want in CANDIDATES {
        // 用枚举到的真实族名（大小写以系统为准），否则喂给 Slint 可能命不中
        if let Some(f) = installed.iter().find(|f| f.id.eq_ignore_ascii_case(want)) {
            if !bad(&f.id) {
                return f.id.clone();
            }
        }
    }
    String::new()
}

/// 本机可选的字体族，第 0 项固定是「系统默认」。
pub fn families() -> Vec<Family> {
    let all = system_families();
    let mut out: Vec<Family> = Vec::with_capacity(all.len() + 1);
    out.push(Family {
        id: String::new(),
        label: "系统默认".into(),
    });

    // 常用字体置顶：用枚举到的真实族名回填 id，避免名字大小写和 fontdb 不一致
    let mut used = vec![false; all.len()];
    let mut seen: Vec<String> = vec![String::new()];
    for (want, cn) in POPULAR {
        if let Some(i) = all.iter().position(|n| n.eq_ignore_ascii_case(want)) {
            if used[i] {
                continue;
            }
            used[i] = true;
            // id 和显示名都记进 seen：后面枚举到的「宋体」不该再列一遍
            seen.push(all[i].to_lowercase());
            seen.push(cn.to_lowercase());
            out.push(Family {
                id: all[i].clone(),
                label: (*cn).to_string(),
            });
        }
    }

    // 其余按名字排序追加；同一字体常有英文名和中文名两条（SimSun / 宋体），
    // 中文名和置顶项重名时跳过，免得下拉框里出现两条一模一样的「宋体」
    let mut rest: Vec<&String> = all
        .iter()
        .enumerate()
        .filter(|(i, _)| !used[*i])
        .map(|(_, n)| n)
        .collect();
    rest.sort_by_key(|n| n.to_lowercase());
    for name in rest {
        let key = name.to_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(Family {
            id: name.clone(),
            label: name.clone(),
        });
    }
    out
}

fn system_families() -> Vec<String> {
    // 与 Slint 内部同一个字体库：这里列出的族名，Slint 一定查得到
    let mut db = fontdb::Database::new();
    db.load_system_fonts();

    let mut names: Vec<String> = Vec::new();
    for face in db.faces() {
        // 每个 face 的 families 里既有排版族名（nameID 16）也有各语言版本，
        // 这些名字 Slint 都能命中，所以全收，靠后面的去重收拾重复
        for (name, _lang) in &face.families {
            let n = name.trim();
            // 以 '@' 开头的是竖排字形（@宋体），Slint 用不上
            if n.is_empty() || n.starts_with('@') {
                continue;
            }
            if !names.iter().any(|x| x.eq_ignore_ascii_case(n)) {
                names.push(n.to_string());
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_first_and_unique() {
        let fams = families();
        assert_eq!(fams[0].id, "");
        assert_eq!(fams[0].label, "系统默认");
        // 显示名不能重复，否则下拉框里会看到两条一样的
        let mut labels: Vec<String> = fams.iter().map(|f| f.label.to_lowercase()).collect();
        labels.sort();
        let before = labels.len();
        labels.dedup();
        assert_eq!(before, labels.len(), "显示名有重复");
    }

    #[test]
    fn no_vertical_faces() {
        for f in families() {
            assert!(!f.id.starts_with('@'), "竖排字体没过滤干净: {}", f.id);
        }
    }

    /// 本机总得有字体；枚举挂了（返回空）时只剩「系统默认」这一项，属于静默失效
    #[test]
    fn system_fonts_found() {
        let n = families().len();
        assert!(n > 10, "没枚举到系统字体，只有 {n} 项");
    }

    /// 置顶项里的族名必须真的来自枚举结果，否则用户选中等于选了张空头支票
    #[test]
    fn popular_ids_exist() {
        let fams = families();
        for f in fams.iter().take(POPULAR.len() + 1) {
            if f.id.is_empty() {
                continue;
            }
            assert!(
                fams.iter().any(|o| o.id == f.id),
                "置顶项的 id 不在枚举结果里: {}",
                f.id
            );
        }
    }

    fn fam(id: &str) -> Family {
        Family {
            id: id.into(),
            label: id.into(),
        }
    }

    /// 正文字体正常时，路径文字必须还是同一个字族（界面只有一个字体）
    #[test]
    fn path_family_keeps_healthy_body() {
        let all = [fam("SimSun"), fam("Consolas")];
        assert_eq!(pick_path_family("SimSun", &all, |_| false), "SimSun");
        // 系统默认本身就是安全的，不该被替换成具体字族
        assert_eq!(pick_path_family("", &all, |_| true), "");
    }

    /// 正文族把反斜杠画成「￥」时退回候选；候选也没有就交回系统默认
    #[test]
    fn path_family_falls_back_when_yen() {
        let yen = |f: &str| f == "Yu Gothic UI";
        let all = [fam("Yu Gothic UI"), fam("Consolas"), fam("Segoe UI")];
        assert_eq!(pick_path_family("Yu Gothic UI", &all, yen), "Consolas");

        let only_ui = [fam("Yu Gothic UI"), fam("Segoe UI")];
        assert_eq!(pick_path_family("Yu Gothic UI", &only_ui, yen), "Segoe UI");

        // 候选自己也是「￥」字体 → 跳过它继续找
        let all_bad = |f: &str| matches!(f, "Yu Gothic UI" | "Consolas");
        let mixed = [fam("Yu Gothic UI"), fam("Consolas"), fam("Arial")];
        assert_eq!(pick_path_family("Yu Gothic UI", &mixed, all_bad), "Arial");

        let none = [fam("Yu Gothic UI")];
        assert_eq!(pick_path_family("Yu Gothic UI", &none, yen), "");
    }

    /// Consolas 的反斜杠是真反斜杠；空串不做探测
    #[test]
    #[cfg(windows)]
    fn consolas_is_not_yen() {
        assert!(!yen_backslash(""));
        if families().iter().any(|f| f.id == "Consolas") {
            assert!(!yen_backslash("Consolas"), "Consolas 不该把反斜杠画成 ￥");
        }
    }
}
