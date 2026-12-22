//! Online lyric providers.
//!
//! Each provider is a two-step lookup: search by name to find candidate tracks,
//! rank candidates strictly by title, artist, album, version tags and duration,
//! then fetch lyrics for the top qualifying candidates until a usable timed LRC
//! is obtained. None of them require an API key, signature or cookie.
//!
//! Two things are worth knowing before reading the code:
//!
//! * **These are undocumented endpoints.** They can change shape without
//!   warning, so every parse is written to fail soft: a provider that returns
//!   something unexpected yields `None` and the caller falls through to the
//!   next source, rather than erroring out.
//! * **They all send the track name and artist to a third party.** That is why
//!   [`beautify_core::config::LyricProvider::Off`] is a first-class option.

use beautify_core::model::Lyrics;
use serde_json::Value;

use crate::http;
use crate::lrc;

/// Maximum top-scoring candidates tried per provider before falling back.
const MAX_CANDIDATE_ATTEMPTS: usize = 3;

/// Where lyrics may come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Netease,
    Qq,
    Kugou,
    Lrclib,
}

impl Provider {
    pub const ALL: [Provider; 4] = [
        Provider::Netease,
        Provider::Qq,
        Provider::Kugou,
        Provider::Lrclib,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Provider::Netease => "netease",
            Provider::Qq => "qq",
            Provider::Kugou => "kugou",
            Provider::Lrclib => "lrclib",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Provider::Netease => "网易云音乐",
            Provider::Qq => "QQ 音乐",
            Provider::Kugou => "酷狗音乐",
            Provider::Lrclib => "LRCLIB（国际曲库）",
        }
    }

    /// Providers to try when this one has nothing.
    ///
    /// Lyrics databases have very different coverage depending on the genre and
    /// the region, so a miss on one is not a miss overall.
    const fn fallbacks(self) -> &'static [Provider] {
        match self {
            Provider::Netease => &[Provider::Qq, Provider::Kugou, Provider::Lrclib],
            Provider::Qq => &[Provider::Kugou, Provider::Netease, Provider::Lrclib],
            Provider::Kugou => &[Provider::Qq, Provider::Netease, Provider::Lrclib],
            Provider::Lrclib => &[Provider::Qq, Provider::Netease, Provider::Kugou],
        }
    }
}

/// A track to look up.
#[derive(Debug, Clone)]
pub struct Track<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    /// GSMTC `SourceAppUserModelId` (e.g. `QQMusic.exe`, `cloudmusic.exe`).
    pub source_app: &'a str,
    /// Milliseconds; used to disambiguate covers and live versions.
    pub duration_ms: i64,
}

/// Choose provider lookup order based on the active media player and track text.
pub fn auto_order(track: &Track<'_>) -> [Provider; 4] {
    let app = track.source_app.to_ascii_lowercase();
    if app.contains("qqmusic") {
        return [
            Provider::Qq,
            Provider::Kugou,
            Provider::Netease,
            Provider::Lrclib,
        ];
    }
    if app.contains("cloudmusic")
        || app.contains("netease")
        || app.contains("yesplaymusic")
        || app.contains("orpheus")
    {
        return [
            Provider::Netease,
            Provider::Qq,
            Provider::Kugou,
            Provider::Lrclib,
        ];
    }
    if app.contains("kugou") || app.contains("kuwo") {
        return [
            Provider::Kugou,
            Provider::Qq,
            Provider::Netease,
            Provider::Lrclib,
        ];
    }
    if app.contains("qishui")
        || app.contains("lx-music")
        || app.contains("listen1")
        || app.contains("musicfree")
    {
        return [
            Provider::Qq,
            Provider::Netease,
            Provider::Kugou,
            Provider::Lrclib,
        ];
    }
    if contains_cjk(track.title) || contains_cjk(track.artist) {
        [
            Provider::Qq,
            Provider::Netease,
            Provider::Kugou,
            Provider::Lrclib,
        ]
    } else {
        [
            Provider::Lrclib,
            Provider::Qq,
            Provider::Netease,
            Provider::Kugou,
        ]
    }
}

/// Look up `track` in player-aware automatic provider order.
pub fn fetch_auto(track: &Track<'_>) -> Option<Lyrics> {
    fetch_in_order(&auto_order(track), track)
}

/// Look up `track`, trying `primary` and then its fallbacks.
///
/// Short-circuits on the first high-confidence hit; if a provider only returns
/// a lower-confidence match, continues checking fallbacks and returns the
/// highest-scoring usable lyric.
pub fn fetch(primary: Provider, track: &Track<'_>) -> Option<Lyrics> {
    let mut order = Vec::with_capacity(Provider::ALL.len());
    order.push(primary);
    order.extend_from_slice(primary.fallbacks());
    fetch_in_order(&order, track)
}

fn high_confidence_score(track: &Track<'_>) -> i32 {
    if track.artist.trim().is_empty() {
        if track.duration_ms > 0 {
            60
        } else {
            45
        }
    } else if track.duration_ms > 0 {
        90
    } else {
        75
    }
}

fn fetch_in_order(order: &[Provider], track: &Track<'_>) -> Option<Lyrics> {
    let threshold = high_confidence_score(track);
    let mut best: Option<(i32, Lyrics)> = None;
    for &provider in order {
        if let Some((score, lyrics)) = fetch_one_scored(provider, track) {
            if score >= threshold {
                tracing::debug!(
                    provider = provider.id(),
                    score,
                    source_app = track.source_app,
                    "lyrics found with high confidence"
                );
                return Some(lyrics);
            }
            if best
                .as_ref()
                .is_none_or(|(best_score, _)| score > *best_score)
            {
                tracing::debug!(
                    provider = provider.id(),
                    score,
                    threshold,
                    "kept tentative lyrics match; checking fallback providers"
                );
                best = Some((score, lyrics));
            }
        }
    }
    best.map(|(_, lyrics)| lyrics)
}

/// Look up `track` on one provider, with no fallback.
pub fn fetch_one(provider: Provider, track: &Track<'_>) -> Option<Lyrics> {
    fetch_one_scored(provider, track).map(|(_, lyrics)| lyrics)
}

fn fetch_one_scored(provider: Provider, track: &Track<'_>) -> Option<(i32, Lyrics)> {
    let result = match provider {
        Provider::Netease => netease(track),
        Provider::Qq => qq(track),
        Provider::Kugou => kugou(track),
        Provider::Lrclib => lrclib(track),
    };
    match result {
        Some((score, mut lyrics)) if !lyrics.is_empty() => {
            lyrics.source = provider.id().to_string();
            Some((score, lyrics))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// A browser User-Agent. Several of these endpoints return an empty body or a
/// redirect for clients that do not look like a browser.
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

fn get_json(url: &str, referer: Option<&str>) -> Option<Value> {
    let mut headers = vec![("User-Agent", USER_AGENT)];
    if let Some(referer) = referer {
        headers.push(("Referer", referer));
    }
    let body = http::get_with_headers(url, 8000, &headers).ok()?;
    serde_json::from_str(&body).ok()
}

fn query(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", k, http::encode_component(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The shared search string: title plus artist, which is what all four
/// providers match on.
fn search_term(track: &Track<'_>) -> String {
    if track.artist.trim().is_empty() {
        track.title.trim().to_string()
    } else {
        format!("{} {}", track.title.trim(), track.artist.trim())
    }
}

fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c as u32,
            0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
        )
    })
}

/// The title with decoration stripped: every bracketed segment — `(Official
/// Video)`, `[MV]`, `【字幕】` — and anything after a ` - ` tail like
/// `- Official Music Video`.
///
/// Streaming sources hand GSMTC titles that carry this junk, and it breaks
/// keyword search. Used for the *first* search attempt, with the raw title
/// kept as the retry: the odd song that lives inside brackets loses nothing
/// but one request.
fn clean_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut depth = 0usize;
    for c in title.chars() {
        match c {
            '(' | '[' | '（' | '【' | '〔' | '［' => depth += 1,
            ')' | ']' | '）' | '】' | '〕' | '］' => {
                depth = depth.saturating_sub(1);
            }
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    // A ` - ` tail is usually a source annotation ("Song - Official MV"), not
    // part of the title. Only a tail that carries one of the known annotation
    // words is stripped, so a genuine two-part title survives; the raw-title
    // retry catches whatever this misses.
    const ASCII_ANNOTATIONS: [&str; 14] = [
        "mv",
        "official",
        "live",
        "remaster",
        "remastered",
        "version",
        "lyrics",
        "lyric",
        "video",
        "audio",
        "hd",
        "4k",
        "cover",
        "instrumental",
    ];
    const CJK_ANNOTATIONS: [&str; 5] = ["字幕", "伴奏", "翻唱", "现场", "纯音乐"];
    for dash in [" - ", " – ", " — ", " － "] {
        if let Some((head, tail)) = out.split_once(dash) {
            let tail_lower = tail.to_lowercase();
            let has_cjk = CJK_ANNOTATIONS.iter().any(|kw| tail_lower.contains(kw));
            let has_word = tail_lower
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| !w.is_empty() && ASCII_ANNOTATIONS.contains(&w));
            if has_cjk || has_word {
                out = head.to_string();
            }
        }
    }
    for marker in [" feat.", " Feat.", " FEAT.", " ft.", " Ft.", " FT."] {
        if let Some((head, _)) = out.split_once(marker) {
            out = head.to_string();
        }
    }
    let cleaned = out.trim().trim_matches(['-', '–', '—', '－']).trim();
    if cleaned.is_empty() {
        // Degenerate: everything was decoration. The raw title still matches.
        title.trim().to_string()
    } else {
        cleaned.to_string()
    }
}

/// The artist string split into the individual names a provider list may
/// match. GSMTC concatenates multiple artists with every separator in use.
fn split_artists(artist: &str) -> Vec<String> {
    artist
        .split(['/', ';', ',', '&', '、', '，', '；'])
        .flat_map(|part| {
            part.split_once(" feat.")
                .or_else(|| part.split_once(" Feat."))
                .or_else(|| part.split_once(" FEAT."))
                .map(|(head, _)| head)
                .or(Some(part))
        })
        .flat_map(|part| {
            part.split_once(" ft.")
                .or_else(|| part.split_once(" Ft."))
                .or_else(|| part.split_once(" FT."))
                .map(|(head, _)| head)
                .or(Some(part))
        })
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

/// Fold high-frequency Traditional Chinese characters used in song titles,
/// artists and album names to Simplified Chinese so cross-region catalogues
/// (e.g. `周杰倫` vs `周杰伦`, `海闊天空` vs `海阔天空`) match cleanly.
fn fold_trad_to_simp(c: char) -> char {
    match c {
        '亞' => '亚',
        '優' => '优',
        '傷' => '伤',
        '傾' => '倾',
        '僅' => '仅',
        '傳' => '传',
        '價' => '价',
        '億' => '亿',
        '儀' => '仪',
        '兒' => '儿',
        '內' => '内',
        '兩' => '两',
        '冊' => '册',
        '凍' => '冻',
        '淨' => '净',
        '準' => '准',
        '凜' => '凛',
        '凱' => '凯',
        '劃' => '划',
        '劉' => '刘',
        '剛' => '刚',
        '創' => '创',
        '劇' => '剧',
        '劍' => '剑',
        '劑' => '剂',
        '動' => '动',
        '務' => '务',
        '勝' => '胜',
        '勞' => '劳',
        '勢' => '势',
        '勵' => '励',
        '勸' => '劝',
        '勳' => '勋',
        '匯' => '汇',
        '區' => '区',
        '協' => '协',
        '單' => '单',
        '賣' => '卖',
        '廠' => '厂',
        '廳' => '厅',
        '歷' => '历',
        '壓' => '压',
        '厭' => '厌',
        '厲' => '厉',
        '參' => '参',
        '雙' => '双',
        '發' => '发',
        '變' => '变',
        '敘' => '叙',
        '疊' => '叠',
        '葉' => '叶',
        '號' => '号',
        '嘆' => '叹',
        '嗎' => '吗',
        '嘗' => '尝',
        '噓' => '嘘',
        '囑' => '嘱',
        '團' => '团',
        '園' => '园',
        '國' => '国',
        '圍' => '围',
        '圖' => '图',
        '圓' => '圆',
        '聖' => '圣',
        '場' => '场',
        '塊' => '块',
        '堅' => '坚',
        '執' => '执',
        '報' => '报',
        '塗' => '涂',
        '塵' => '尘',
        '墊' => '垫',
        '墜' => '坠',
        '墮' => '堕',
        '壇' => '坛',
        '壞' => '坏',
        '壘' => '垒',
        '壯' => '壮',
        '聲' => '声',
        '壺' => '壶',
        '壽' => '寿',
        '夠' => '够',
        '夢' => '梦',
        '夾' => '夹',
        '奪' => '夺',
        '奮' => '奋',
        '妝' => '妆',
        '婦' => '妇',
        '媽' => '妈',
        '婁' => '娄',
        '嬌' => '娇',
        '娛' => '娱',
        '嬰' => '婴',
        '嬸' => '婶',
        '學' => '学',
        '孫' => '孙',
        '寧' => '宁',
        '實' => '实',
        '審' => '审',
        '寫' => '写',
        '寬' => '宽',
        '寵' => '宠',
        '寶' => '宝',
        '將' => '将',
        '專' => '专',
        '尋' => '寻',
        '對' => '对',
        '導' => '导',
        '層' => '层',
        '屆' => '届',
        '屬' => '属',
        '岡' => '冈',
        '島' => '岛',
        '峽' => '峡',
        '嶺' => '岭',
        '嶽' => '岳',
        '巔' => '巅',
        '幣' => '币',
        '帥' => '帅',
        '師' => '师',
        '帳' => '帐',
        '帶' => '带',
        '幀' => '帧',
        '幫' => '帮',
        '廣' => '广',
        '莊' => '庄',
        '慶' => '庆',
        '庫' => '库',
        '應' => '应',
        '廟' => '庙',
        '廢' => '废',
        '開' => '开',
        '異' => '异',
        '棄' => '弃',
        '張' => '张',
        '強' => '强',
        '彈' => '弹',
        '當' => '当',
        '錄' => '录',
        '徹' => '彻',
        '徑' => '径',
        '從' => '从',
        '復' => '复',
        '憶' => '忆',
        '憂' => '忧',
        '態' => '态',
        '懷' => '怀',
        '懸' => '悬',
        '憐' => '怜',
        '總' => '总',
        '懇' => '恳',
        '惡' => '恶',
        '惱' => '恼',
        '愛' => '爱',
        '慘' => '惨',
        '懲' => '惩',
        '懶' => '懒',
        '戀' => '恋',
        '戲' => '戏',
        '戰' => '战',
        '戶' => '户',
        '撲' => '扑',
        '擁' => '拥',
        '擇' => '择',
        '擊' => '击',
        '擋' => '挡',
        '擔' => '担',
        '據' => '据',
        '擠' => '挤',
        '擬' => '拟',
        '擴' => '扩',
        '擺' => '摆',
        '擾' => '扰',
        '攝' => '摄',
        '攤' => '摊',
        '攪' => '搅',
        '攬' => '揽',
        '敵' => '敌',
        '數' => '数',
        '斂' => '敛',
        '斃' => '毙',
        '斷' => '断',
        '無' => '无',
        '時' => '时',
        '晉' => '晋',
        '晝' => '昼',
        '暈' => '晕',
        '暢' => '畅',
        '暫' => '暂',
        '曆' => '历',
        '曉' => '晓',
        '曖' => '暧',
        '曠' => '旷',
        '曬' => '晒',
        '書' => '书',
        '會' => '会',
        '朧' => '胧',
        '東' => '东',
        '條' => '条',
        '來' => '来',
        '楊' => '杨',
        '傑' => '杰',
        '極' => '极',
        '構' => '构',
        '槍' => '枪',
        '樣' => '样',
        '標' => '标',
        '樞' => '枢',
        '樓' => '楼',
        '樂' => '乐',
        '樹' => '树',
        '橋' => '桥',
        '機' => '机',
        '橫' => '横',
        '檔' => '档',
        '檢' => '检',
        '櫻' => '樱',
        '欄' => '栏',
        '權' => '权',
        '歡' => '欢',
        '歐' => '欧',
        '歲' => '岁',
        '殘' => '残',
        '殼' => '壳',
        '毀' => '毁',
        '畢' => '毕',
        '氣' => '气',
        '決' => '决',
        '沒' => '没',
        '況' => '况',
        '洩' => '泄',
        '潔' => '洁',
        '淺' => '浅',
        '測' => '测',
        '濟' => '济',
        '渾' => '浑',
        '濃' => '浓',
        '湧' => '涌',
        '濤' => '涛',
        '濫' => '滥',
        '濱' => '滨',
        '瀉' => '泻',
        '灣' => '湾',
        '淚' => '泪',
        '溫' => '温',
        '濁' => '浊',
        '濕' => '湿',
        '灑' => '洒',
        '滿' => '满',
        '滅' => '灭',
        '點' => '点',
        '煉' => '炼',
        '煙' => '烟',
        '煩' => '烦',
        '熱' => '热',
        '燒' => '烧',
        '燈' => '灯',
        '燙' => '烫',
        '營' => '营',
        '燦' => '灿',
        '燭' => '烛',
        '爛' => '烂',
        '爭' => '争',
        '為' => '为',
        '爺' => '爷',
        '爾' => '尔',
        '牆' => '墙',
        '牽' => '牵',
        '犧' => '牺',
        '狀' => '状',
        '猶' => '犹',
        '獨' => '独',
        '獄' => '狱',
        '獅' => '狮',
        '獎' => '奖',
        '獸' => '兽',
        '獻' => '献',
        '貓' => '猫',
        '現' => '现',
        '環' => '环',
        '瓊' => '琼',
        '畫' => '画',
        '疇' => '畴',
        '療' => '疗',
        '瘋' => '疯',
        '癒' => '愈',
        '癡' => '痴',
        '皺' => '皱',
        '盤' => '盘',
        '盧' => '卢',
        '監' => '监',
        '盡' => '尽',
        '眾' => '众',
        '睜' => '睁',
        '瞞' => '瞒',
        '矚' => '瞩',
        '矯' => '矫',
        '碼' => '码',
        '確' => '确',
        '礙' => '碍',
        '礦' => '矿',
        '礫' => '砾',
        '離' => '离',
        '禮' => '礼',
        '禱' => '祷',
        '種' => '种',
        '稱' => '称',
        '積' => '积',
        '穩' => '稳',
        '窮' => '穷',
        '竊' => '窃',
        '競' => '竞',
        '筆' => '笔',
        '築' => '筑',
        '箋' => '笺',
        '簡' => '简',
        '簫' => '箫',
        '簽' => '签',
        '籃' => '篮',
        '籌' => '筹',
        '籠' => '笼',
        '粵' => '粤',
        '糧' => '粮',
        '紅' => '红',
        '紀' => '纪',
        '約' => '约',
        '純' => '纯',
        '紙' => '纸',
        '級' => '级',
        '紛' => '纷',
        '納' => '纳',
        '縱' => '纵',
        '細' => '细',
        '紳' => '绅',
        '組' => '组',
        '終' => '终',
        '絆' => '绊',
        '結' => '结',
        '絕' => '绝',
        '給' => '给',
        '絡' => '络',
        '統' => '统',
        '絲' => '丝',
        '綁' => '绑',
        '經' => '经',
        '綜' => '综',
        '綠' => '绿',
        '維' => '维',
        '綱' => '纲',
        '網' => '网',
        '綴' => '缀',
        '緊' => '紧',
        '緒' => '绪',
        '線' => '线',
        '締' => '締',
        '編' => '编',
        '緩' => '缓',
        '緬' => '缅',
        '緯' => '纬',
        '練' => '练',
        '緣' => '缘',
        '縣' => '县',
        '縮' => '缩',
        '績' => '绩',
        '織' => '织',
        '繞' => '绕',
        '繪' => '绘',
        '繽' => '缤',
        '繳' => '缴',
        '繼' => '继',
        '續' => '续',
        '纏' => '缠',
        '纖' => '纤',
        '纜' => '缆',
        '罰' => '罚',
        '罵' => '骂',
        '罷' => '罢',
        '羅' => '罗',
        '羈' => '羁',
        '義' => '义',
        '習' => '习',
        '翹' => '翘',
        '聯' => '联',
        '聰' => '聪',
        '職' => '职',
        '聽' => '听',
        '聾' => '聋',
        '肅' => '肃',
        '脈' => '脉',
        '脫' => '脱',
        '脹' => '胀',
        '腦' => '脑',
        '腳' => '脚',
        '腫' => '肿',
        '腸' => '肠',
        '膠' => '胶',
        '膚' => '肤',
        '膩' => '腻',
        '膽' => '胆',
        '臉' => '脸',
        '臘' => '腊',
        '臟' => '脏',
        '臨' => '临',
        '臺' => '台',
        '與' => '与',
        '興' => '兴',
        '舉' => '举',
        '舊' => '旧',
        '艙' => '舱',
        '艦' => '舰',
        '艱' => '艰',
        '艷' => '艳',
        '藝' => '艺',
        '節' => '节',
        '莖' => '茎',
        '華' => '华',
        '萬' => '万',
        '著' => '着',
        '蓋' => '盖',
        '蓮' => '莲',
        '蔣' => '蒋',
        '蕭' => '萧',
        '薩' => '萨',
        '藍' => '蓝',
        '藥' => '药',
        '蘇' => '苏',
        '蘋' => '苹',
        '蘭' => '兰',
        '處' => '处',
        '虛' => '虚',
        '虧' => '亏',
        '蟲' => '虫',
        '蝕' => '蚀',
        '蝦' => '虾',
        '蟬' => '蝉',
        '衛' => '卫',
        '衝' => '冲',
        '補' => '补',
        '裝' => '装',
        '裏' | '裡' => '里',
        '製' => '制',
        '複' => '复',
        '褲' => '裤',
        '襪' => '袜',
        '襯' => '衬',
        '襲' => '袭',
        '見' => '见',
        '規' => '规',
        '視' => '视',
        '親' => '亲',
        '覺' => '觉',
        '覽' => '览',
        '觀' => '观',
        '觸' => '触',
        '計' => '计',
        '訂' => '订',
        '訊' => '讯',
        '討' => '讨',
        '記' => '记',
        '訪' => '访',
        '設' => '设',
        '許' => '许',
        '訴' => '诉',
        '証' | '證' => '证',
        '評' => '评',
        '詞' => '词',
        '詩' => '诗',
        '該' => '该',
        '詳' => '详',
        '語' => '语',
        '誤' => '误',
        '說' => '说',
        '誰' => '谁',
        '課' => '课',
        '調' => '调',
        '談' => '谈',
        '請' => '请',
        '諒' => '谅',
        '論' => '论',
        '諦' => '谛',
        '謎' => '谜',
        '講' => '讲',
        '謝' => '谢',
        '謠' => '谣',
        '謙' => '谦',
        '謹' => '谨',
        '譚' => '谭',
        '譜' => '谱',
        '警' => '警',
        '譯' => '译',
        '議' => '议',
        '護' => '护',
        '譽' => '誉',
        '讀' => '读',
        '讓' => '让',
        '讚' => '赞',
        '貝' => '贝',
        '貞' => '贞',
        '負' => '负',
        '財' => '财',
        '貧' => '贫',
        '貨' => '货',
        '貫' => '贯',
        '責' => '责',
        '貴' => '贵',
        '買' => '买',
        '費' => '费',
        '貼' => '贴',
        '賀' => '贺',
        '資' => '资',
        '賈' => '贾',
        '賞' => '赏',
        '賢' => '贤',
        '質' => '质',
        '賴' => '赖',
        '賺' => '赚',
        '賽' => '赛',
        '贈' => '赠',
        '贊' => '赞',
        '贏' => '赢',
        '趕' => '赶',
        '趙' => '赵',
        '跡' => '迹',
        '躍' => '跃',
        '車' => '车',
        '軌' => '轨',
        '軒' => '轩',
        '軟' => '软',
        '較' => '较',
        '載' => '载',
        '輕' => '轻',
        '輪' => '轮',
        '輯' => '辑',
        '輝' => '辉',
        '輩' => '辈',
        '轉' => '转',
        '轍' => '辙',
        '辭' => '辞',
        '辦' => '办',
        '這' => '这',
        '連' => '连',
        '進' => '进',
        '遊' => '游',
        '運' => '运',
        '過' => '过',
        '達' => '达',
        '違' => '违',
        '遙' => '遥',
        '遠' => '远',
        '適' => '适',
        '遲' => '迟',
        '遷' => '迁',
        '選' => '选',
        '遺' => '遗',
        '邁' => '迈',
        '還' => '还',
        '邊' => '边',
        '鄧' => '邓',
        '鄭' => '郑',
        '鄰' => '邻',
        '醜' => '丑',
        '醫' => '医',
        '釋' => '释',
        '針' => '针',
        '鈴' => '铃',
        '銀' => '银',
        '銅' => '铜',
        '銘' => '铭',
        '銷' => '销',
        '鋒' => '锋',
        '錯' => '错',
        '鋼' => '钢',
        '錢' => '钱',
        '錦' => '锦',
        '錫' => '锡',
        '鍋' => '锅',
        '鍛' => '锻',
        '鍵' => '键',
        '鍾' | '鐘' => '钟',
        '鎖' => '锁',
        '鎮' => '镇',
        '鏡' => '镜',
        '鐵' => '铁',
        '鑒' => '鉴',
        '鑽' => '钻',
        '長' => '长',
        '門' => '门',
        '閃' => '闪',
        '閉' => '闭',
        '閒' => '闲',
        '間' => '间',
        '悶' => '闷',
        '聞' => '闻',
        '閣' => '阁',
        '閱' => '阅',
        '闊' => '阔',
        '關' => '关',
        '闖' => '闯',
        '闡' => '阐',
        '問' => '问',
        '陽' => '阳',
        '陰' => '阴',
        '陳' => '陈',
        '陸' => '陆',
        '際' => '际',
        '隱' => '隐',
        '雜' => '杂',
        '雞' => '鸡',
        '難' => '难',
        '雲' => '云',
        '電' => '电',
        '霧' => '雾',
        '靈' => '灵',
        '靜' => '静',
        '韓' => '韩',
        '韻' => '韵',
        '響' => '响',
        '頁' => '页',
        '頂' => '顶',
        '項' => '项',
        '順' => '顺',
        '須' => '须',
        '頌' => '颂',
        '預' => '预',
        '頑' => '顽',
        '頓' => '顿',
        '領' => '领',
        '頗' => '颇',
        '頸' => '颈',
        '頭' => '头',
        '頰' => '颊',
        '頻' => '频',
        '顆' => '颗',
        '題' => '题',
        '額' => '额',
        '顏' => '颜',
        '願' => '愿',
        '類' => '类',
        '顧' => '顾',
        '顫' => '颤',
        '顯' => '显',
        '風' => '风',
        '飄' => '飘',
        '飛' => '飞',
        '飯' => '饭',
        '飲' => '饮',
        '飽' => '饱',
        '飾' => '饰',
        '餅' => '饼',
        '養' => '养',
        '餘' => '余',
        '館' => '馆',
        '饒' => '饶',
        '馬' => '马',
        '駐' => '驻',
        '駕' => '驾',
        '駝' => '驼',
        '駛' => '驶',
        '驅' => '驱',
        '驕' => '骄',
        '驗' => '验',
        '驚' => '惊',
        '驟' => '骤',
        '體' => '体',
        '髮' => '发',
        '鬆' => '松',
        '鬍' => '胡',
        '鬧' => '闹',
        '鬱' => '郁',
        '魚' => '鱼',
        '魯' => '鲁',
        '鮮' => '鲜',
        '鯨' => '鲸',
        '鳥' => '鸟',
        '鳳' => '凤',
        '鳴' => '鸣',
        '鴉' => '鸦',
        '鴨' => '鸭',
        '鴻' => '鸿',
        '鴿' => '鸽',
        '鵝' => '鹅',
        '鶴' => '鹤',
        '鷹' => '鹰',
        '麗' => '丽',
        '麥' => '麦',
        '麵' => '面',
        '黃' => '黄',
        '黨' => '党',
        '齊' => '齐',
        '齒' => '齿',
        '齡' => '龄',
        '龍' => '龙',
        '龜' => '龟',
        '倫' => '伦',
        '個' => '个',
        '們' => '们',
        '吳' => '吴',
        '週' => '周',
        '歸' => '归',
        '麼' => '么',
        _ => c,
    }
}

/// Normalize a name for comparison: fold full-width ASCII, fold common
/// Traditional Chinese to Simplified, strip punctuation/spaces, and lowercase.
fn normalize_key(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            '\u{3000}' => ' ',
            other => fold_trad_to_simp(other),
        })
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Version/arrangement markers that distinguish covers, live cuts,
/// instrumentals, remixes and alternate language/vocal versions from studio originals.
const FLAG_COVER: u8 = 1 << 0;
const FLAG_LIVE: u8 = 1 << 1;
const FLAG_INSTRUMENTAL: u8 = 1 << 2;
const FLAG_REMIX: u8 = 1 << 3;
const FLAG_VARIANT: u8 = 1 << 4;

fn detect_version_flags(title: &str, album: &str) -> u8 {
    let combined = format!("{title} {album}");
    let normalized: String = combined
        .chars()
        .map(|c| match c {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            other => fold_trad_to_simp(other),
        })
        .flat_map(|c| c.to_lowercase())
        .collect();

    let mut flags = 0u8;
    let has_ascii_word = |words: &[&str]| -> bool {
        normalized
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| !w.is_empty() && words.contains(&w))
    };

    if has_ascii_word(&["cover"])
        || normalized.contains("翻唱")
        || normalized.contains("翻自")
        || normalized.contains("原唱")
        || normalized.contains("致敬")
    {
        flags |= FLAG_COVER;
    }
    if has_ascii_word(&["live", "unplugged"])
        || normalized.contains("现场")
        || normalized.contains("演唱会")
        || normalized.contains("巡回")
        || normalized.contains("音乐节")
        || normalized.contains("不插电")
    {
        flags |= FLAG_LIVE;
    }
    if has_ascii_word(&["instrumental", "karaoke", "inst", "bgm"])
        || normalized.contains("off vocal")
        || normalized.contains("伴奏")
        || normalized.contains("纯音乐")
        || normalized.contains("钢琴版")
        || normalized.contains("吉他版")
        || normalized.contains("管弦乐")
        || normalized.contains("交响")
        || normalized.contains("八音盒")
        || normalized.contains("消音")
        || normalized.contains("卡拉ok")
        || normalized.contains("铃声")
        || normalized.contains("片段")
    {
        flags |= FLAG_INSTRUMENTAL;
    }
    if has_ascii_word(&["dj", "remix", "mashup", "nightcore"])
        || normalized.contains("sped up")
        || normalized.contains("slowed")
        || normalized.contains("0.8x")
        || normalized.contains("0.85x")
        || normalized.contains("0.9x")
        || normalized.contains("1.2x")
        || normalized.contains("1.25x")
        || normalized.contains("电音")
        || normalized.contains("慢摇")
        || normalized.contains("加速版")
        || normalized.contains("降调")
        || normalized.contains("升调")
        || normalized.contains("变速")
        || normalized.contains("降速")
        || normalized.contains("加速")
        || normalized.contains("慢速")
    {
        flags |= FLAG_REMIX;
    }
    if has_ascii_word(&["acoustic", "demo"])
        || normalized.contains("粤语版")
        || normalized.contains("粤语")
        || normalized.contains("国语版")
        || normalized.contains("英文版")
        || normalized.contains("日文版")
        || normalized.contains("女声版")
        || normalized.contains("男声版")
        || normalized.contains("合唱版")
        || normalized.contains("对唱版")
        || normalized.contains("独唱版")
        || normalized.contains("室内乐版")
        || normalized.contains("弦乐版")
        || normalized.contains("民谣版")
        || normalized.contains("抒情版")
        || normalized.contains("摇滚版")
        || normalized.contains("木吉他版")
        || normalized.contains("原声版")
        || normalized.contains("旧版")
        || normalized.contains("新版")
        || normalized.contains("重生版")
        || normalized.contains("重制版")
    {
        flags |= FLAG_VARIANT;
    }
    flags
}

fn has_ascii_alpha(s: &str) -> bool {
    s.chars().any(|c| c.is_ascii_alphabetic())
}

/// True only when one side uses CJK and the other uses Latin-only script
/// (e.g. `"Jay Chou"` vs `"周杰伦"`), preventing same-script unrelated artists
/// from invoking the cross-language alias fallback.
fn is_cross_script_artist_pair(track_artist: &str, cand_artists: &[String]) -> bool {
    let track_cjk = contains_cjk(track_artist);
    let track_latin_only = !track_cjk && has_ascii_alpha(track_artist);
    cand_artists.iter().any(|cand| {
        let cand_cjk = contains_cjk(cand);
        let cand_latin_only = !cand_cjk && has_ascii_alpha(cand);
        (track_cjk && cand_latin_only) || (track_latin_only && cand_cjk)
    })
}

/// Safe fuzzy match between two normalized strings, guarding against short
/// titles (e.g. `爱情` vs `爱情转移`, `兜圈` vs `兜圈圈`) colliding on substrings.
fn safe_normalized_match(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let a_len = a.chars().count();
    let b_len = b.chars().count();
    let (short, long, short_len, long_len) = if a_len <= b_len {
        (a, b, a_len, b_len)
    } else {
        (b, a, b_len, a_len)
    };
    short_len >= 4 && short_len * 2 >= long_len && long.contains(short)
}

/// Extract canonical normalized aliases for an artist string, handling:
/// - Bracketed bilingual aliases: `周杰伦 (Jay Chou)` -> `周杰伦`, `jaychou`
/// - Kana/reading annotations: `藤原聡 (ふじはら さとし)` -> `藤原聡`
/// - Mixed Latin+CJK stage names: `Ella陈嘉桦`, `G.E.M.邓紫棋` -> `陈嘉桦`, `ella`
///
/// Deliberately does NOT treat arbitrary CJK substrings as aliases, so fan or
/// cover accounts like `林宥嘉的小迷弟` never match `林宥嘉`.
fn artist_aliases(raw: &str) -> Vec<String> {
    let mut aliases = Vec::new();
    let full = normalize_key(raw);
    if !full.is_empty() {
        aliases.push(full);
    }

    let mut outer = String::with_capacity(raw.len());
    let mut inner = String::new();
    let mut depth = 0usize;
    for c in raw.chars() {
        match c {
            '(' | '[' | '（' | '【' | '〔' | '［' => {
                if depth == 0 {
                    inner.clear();
                } else {
                    inner.push(c);
                }
                depth += 1;
            }
            ')' | ']' | '）' | '】' | '〕' | '］' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let norm_inner = normalize_key(&inner);
                    if !norm_inner.is_empty() && !aliases.contains(&norm_inner) {
                        aliases.push(norm_inner);
                    }
                    inner.clear();
                } else {
                    inner.push(c);
                }
            }
            _ if depth == 0 => outer.push(c),
            _ => inner.push(c),
        }
    }

    let norm_outer = normalize_key(&outer);
    if !norm_outer.is_empty() && !aliases.contains(&norm_outer) {
        aliases.push(norm_outer.clone());
    }

    // Bilingual concatenated stage names like `Ella陈嘉桦` or `G.E.M.邓紫棋`:
    // expose the CJK half (>=2 CJK chars) and Latin half (>=3 letters) as aliases.
    if contains_cjk(&outer) && has_ascii_alpha(&outer) {
        let cjk_only: String = norm_outer
            .chars()
            .filter(|&c| contains_cjk_char(c))
            .collect();
        if cjk_only.chars().count() >= 2 && !aliases.contains(&cjk_only) {
            aliases.push(cjk_only);
        }
        let latin_only: String = norm_outer
            .chars()
            .filter(|c| c.is_ascii_alphabetic())
            .collect();
        if latin_only.len() >= 3 && !aliases.contains(&latin_only) {
            aliases.push(latin_only);
        }
    }

    aliases
}

fn contains_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
    )
}

/// Match an artist name against a candidate artist via normalized exact aliases.
fn artist_names_match(a: &str, b: &str) -> bool {
    let a_aliases = artist_aliases(a);
    if a_aliases.is_empty() {
        return false;
    }
    let b_aliases = artist_aliases(b);
    if b_aliases.is_empty() {
        return false;
    }
    a_aliases
        .iter()
        .any(|aa| b_aliases.iter().any(|ba| aa == ba))
}

#[derive(Debug, Clone, Copy)]
struct CandidateMeta<'a> {
    title: &'a str,
    artists: &'a [String],
    album: &'a str,
    duration_ms: i64,
}

fn min_accept_score(track: &Track<'_>) -> i32 {
    if track.artist.trim().is_empty() {
        45
    } else {
        55
    }
}

/// Score a candidate track against `track`.
///
/// Returns `None` when the candidate fails the minimum confidence threshold
/// (e.g. wrong title, wrong artist / cover, severe duration mismatch) so the
/// caller never settles for an unrelated song and falls through to the next
/// provider instead.
fn score_candidate(cand: &CandidateMeta<'_>, track: &Track<'_>) -> Option<i32> {
    let track_raw = normalize_key(track.title);
    let track_clean = normalize_key(&clean_title(track.title));
    if track_raw.is_empty() && track_clean.is_empty() {
        return None;
    }

    let cand_raw = normalize_key(cand.title);
    let cand_clean = normalize_key(&clean_title(cand.title));

    let title_score = if (!track_clean.is_empty() && cand_clean == track_clean)
        || (!track_raw.is_empty() && cand_raw == track_raw)
    {
        45
    } else if safe_normalized_match(&cand_clean, &track_clean)
        || safe_normalized_match(&cand_raw, &track_raw)
    {
        25
    } else {
        return None;
    };

    let mut score = title_score;

    // Slight tie-breaker preferring undecorated studio titles over bracketed
    // editions (e.g. `样子` over `样子 (合唱版)` / `样子 (电视剧主题曲)`) when
    // the playing track itself carries no bracketed decoration.
    if title_score == 45 && track_raw == track_clean && cand_raw != cand_clean {
        score -= 4;
    }

    // Version / arrangement agreement (strongly penalize unwanted covers, live
    // versions, instrumentals, DJ remixes and alternate language/vocal versions).
    let track_flags = detect_version_flags(track.title, track.album);
    let cand_flags = detect_version_flags(cand.title, cand.album);
    let unwanted = cand_flags & !track_flags;
    if (unwanted & (FLAG_COVER | FLAG_LIVE | FLAG_INSTRUMENTAL | FLAG_REMIX)) != 0 {
        score -= 35;
    }
    if (unwanted & FLAG_VARIANT) != 0 {
        score -= 25;
    }
    if (cand_flags & track_flags) != 0 {
        score += 10;
    }
    if (track_flags & !cand_flags) != 0 {
        score -= 15;
    }

    // Album agreement.
    let album_matched = if !track.album.trim().is_empty() && !cand.album.trim().is_empty() {
        let ta = normalize_key(&clean_title(track.album));
        let ca = normalize_key(&clean_title(cand.album));
        let tr = normalize_key(track.album);
        let cr = normalize_key(cand.album);
        safe_normalized_match(&ca, &ta) || safe_normalized_match(&cr, &tr)
    } else {
        false
    };
    if album_matched {
        score += 15;
    }

    // Duration agreement (strong penalty for mismatched cuts that cannot sync,
    // and demote <60s ringtones/snippets when the track duration is unknown).
    let duration_delta = if track.duration_ms > 0 && cand.duration_ms > 0 {
        let delta = (cand.duration_ms - track.duration_ms).abs();
        if delta <= 2_000 {
            score += 20;
        } else if delta <= 5_000 {
            score += 12;
        } else if delta <= 10_000 {
            // Neutral tolerance for minor intro/outro differences.
        } else if delta <= 20_000 {
            score -= 15;
        } else {
            score -= 35;
        }
        Some(delta)
    } else {
        if track.duration_ms <= 0 && cand.duration_ms > 0 && cand.duration_ms < 60_000 {
            score -= 20;
        }
        None
    };

    // Artist verification.
    if !track.artist.trim().is_empty() {
        let wanted = split_artists(track.artist);
        let matched = wanted
            .iter()
            .filter(|name| {
                cand.artists
                    .iter()
                    .any(|other| artist_names_match(other, name))
            })
            .count();
        let album_is_distinct_from_title = if !track.album.trim().is_empty() {
            let ta = normalize_key(&clean_title(track.album));
            !ta.is_empty()
                && !safe_normalized_match(&ta, &track_clean)
                && !safe_normalized_match(&ta, &track_raw)
        } else {
            false
        };
        if matched > 0 {
            if matched == wanted.len() {
                score += 35;
            } else {
                score += 28;
            }
            // Demote covers/duets that add unrequested artists alongside the
            // target singer (e.g. `孙燕姿/杨紫` or `陈布灵/陳信延/林宥嘉`).
            let extra_cand = cand
                .artists
                .iter()
                .filter(|other| !wanted.iter().any(|w| artist_names_match(other, w)))
                .count();
            if extra_cand > 0 {
                score -= ((extra_cand as i32) * 8).min(20);
                if wanted.len() == 1
                    && cand
                        .artists
                        .first()
                        .is_some_and(|first| !artist_names_match(first, &wanted[0]))
                {
                    score -= 6;
                }
            }
        } else if album_matched
            && album_is_distinct_from_title
            && is_cross_script_artist_pair(track.artist, cand.artists)
            && duration_delta.is_some_and(|d| d <= 2_500)
        {
            // Cross-language artist alias (e.g. "Jay Chou" vs "周杰伦") backed
            // by an exact non-self-titled album and duration match.
            score -= 10;
        } else {
            score -= 45;
        }
    }

    (score >= min_accept_score(track)).then_some(score)
}

/// Build a `Lyrics` from an LRC document, rejecting unparseable documents,
/// pure-instrumental placeholders, and credit-only copyright stubs.
fn from_lrc(text: &str) -> Option<Lyrics> {
    let parsed = lrc::parse(text);
    is_usable_lyrics(&parsed).then_some(parsed)
}

fn is_usable_lyrics(lyrics: &Lyrics) -> bool {
    let non_empty: Vec<&str> = lyrics
        .lines
        .iter()
        .map(|l| l.text.trim())
        .filter(|t| !t.is_empty())
        .collect();
    if non_empty.is_empty() {
        return false;
    }

    const PLACEHOLDERS: [&str; 6] = [
        "纯音乐",
        "请欣赏",
        "暂无歌词",
        "没有填词",
        "no lyrics",
        "instrumental",
    ];
    if non_empty.len() <= 2
        && non_empty.iter().all(|line| {
            let lower = line.to_lowercase();
            PLACEHOLDERS.iter().any(|p| lower.contains(p))
        })
    {
        return false;
    }

    const CREDIT_MARKERS: [&str; 12] = [
        "作词",
        "作曲",
        "编曲",
        "制作人",
        "词：",
        "曲：",
        "词:",
        "曲:",
        "lyricist",
        "composer",
        "arranger",
        "演唱",
    ];
    !(non_empty.len() <= 3
        && non_empty.iter().all(|line| {
            let lower = line.to_lowercase();
            CREDIT_MARKERS.iter().any(|m| lower.contains(m))
        }))
}

/// Search strings for providers, most specific first.
fn search_terms(track: &Track<'_>) -> Vec<String> {
    let cleaned = clean_title(track.title);
    let raw = track.title.trim();
    let artist = track.artist.trim();
    let mut terms = Vec::new();
    if !cleaned.is_empty() && !artist.is_empty() {
        terms.push(format!("{cleaned} {artist}"));
        let parts = split_artists(artist);
        if parts.len() >= 2 && parts[0] != artist {
            terms.push(format!("{cleaned} {}", parts[0]));
        }
    }
    if !raw.is_empty() && !artist.is_empty() && raw != cleaned {
        terms.push(format!("{raw} {artist}"));
    }
    if !cleaned.is_empty() {
        terms.push(cleaned);
    }
    if !raw.is_empty() {
        terms.push(raw.to_string());
    }
    terms.dedup();
    terms
}

// ---------------------------------------------------------------------------
// NetEase Cloud Music
// ---------------------------------------------------------------------------

fn netease(track: &Track<'_>) -> Option<(i32, Lyrics)> {
    let threshold = high_confidence_score(track);
    let mut best: Option<(i32, Lyrics)> = None;
    for term in search_terms(track) {
        if let Some((score, lyrics)) = netease_search(&term, track) {
            if score >= threshold {
                return Some((score, lyrics));
            }
            if best.as_ref().is_none_or(|(b, _)| score > *b) {
                best = Some((score, lyrics));
            }
        }
    }
    best
}

fn netease_search(term: &str, track: &Track<'_>) -> Option<(i32, Lyrics)> {
    if term.trim().is_empty() {
        return None;
    }
    let endpoints = [
        format!(
            "https://music.163.com/api/search/get/web?{}",
            query(&[
                ("s", term.to_string()),
                ("type", "1".into()),
                ("offset", "0".into()),
                ("total", "true".into()),
                ("limit", "15".into()),
            ])
        ),
        format!(
            "https://music.163.com/api/cloudsearch/pc?{}",
            query(&[
                ("s", term.to_string()),
                ("type", "1".into()),
                ("offset", "0".into()),
                ("limit", "15".into()),
            ])
        ),
    ];

    let mut tried_ids: Vec<i64> = Vec::new();
    for url in &endpoints {
        let Some(json) = get_json(url, None) else {
            continue;
        };
        let Some(songs) = json
            .get("result")
            .and_then(|r| r.get("songs"))
            .and_then(|s| s.as_array())
        else {
            continue;
        };
        if songs.is_empty() {
            continue;
        }

        let mut ranked: Vec<(i32, i64)> = Vec::new();
        for song in songs {
            let Some(song_id) = song.get("id").and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            }) else {
                continue;
            };
            if tried_ids.contains(&song_id) {
                continue;
            }
            let title = song.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let artists: Vec<String> = song
                .get("artists")
                .or_else(|| song.get("ar"))
                .and_then(|a| a.as_array())
                .map(|artists| {
                    artists
                        .iter()
                        .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let album = song
                .get("album")
                .or_else(|| song.get("al"))
                .and_then(|a| a.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");
            let duration = song
                .get("duration")
                .or_else(|| song.get("dt"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let cand = CandidateMeta {
                title,
                artists: &artists,
                album,
                duration_ms: duration,
            };
            if let Some(score) = score_candidate(&cand, track) {
                ranked.push((score, song_id));
            }
        }

        // Stable sort descending so ties preserve NetEase's own ranking.
        ranked.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (score, song_id) in ranked.into_iter().take(MAX_CANDIDATE_ATTEMPTS) {
            tried_ids.push(song_id);
            if let Some(lyrics) = netease_download(song_id) {
                return Some((score, lyrics));
            }
        }
    }
    None
}

fn netease_download(song_id: i64) -> Option<Lyrics> {
    let url = format!(
        "https://music.163.com/api/song/lyric?{}",
        query(&[
            ("id", song_id.to_string()),
            ("lv", "1".into()),
            ("kv", "1".into()),
            ("tv", "-1".into()),
        ])
    );
    let json = get_json(&url, None)?;
    from_lrc(json.get("lrc")?.get("lyric")?.as_str()?)
}

// ---------------------------------------------------------------------------
// QQ Music
// ---------------------------------------------------------------------------

fn qq(track: &Track<'_>) -> Option<(i32, Lyrics)> {
    let threshold = high_confidence_score(track);
    let mut best: Option<(i32, Lyrics)> = None;
    for term in search_terms(track) {
        if let Some((score, lyrics)) = qq_search(&term, track) {
            if score >= threshold {
                return Some((score, lyrics));
            }
            if best.as_ref().is_none_or(|(b, _)| score > *b) {
                best = Some((score, lyrics));
            }
        }
    }
    best
}

fn qq_search(term: &str, track: &Track<'_>) -> Option<(i32, Lyrics)> {
    if term.trim().is_empty() {
        return None;
    }
    let url = format!(
        "https://c.y.qq.com/soso/fcgi-bin/client_search_cp?{}",
        query(&[
            ("format", "json".into()),
            ("p", "1".into()),
            ("n", "20".into()),
            ("w", term.to_string()),
        ])
    );
    let json = get_json(&url, Some("https://y.qq.com/"))?;
    let list = json.get("data")?.get("song")?.get("list")?.as_array()?;

    let mut ranked: Vec<(i32, &str)> = Vec::new();
    for song in list {
        let Some(song_mid) = song.get("songmid").and_then(|v| v.as_str()) else {
            continue;
        };
        let title = song.get("songname").and_then(|v| v.as_str()).unwrap_or("");
        let artists: Vec<String> = song
            .get("singer")
            .and_then(|v| v.as_array())
            .map(|singers| {
                singers
                    .iter()
                    .filter_map(|s| s.get("name").and_then(|n| n.as_str()))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let album = song.get("albumname").and_then(|v| v.as_str()).unwrap_or("");
        let interval = song.get("interval").and_then(|v| v.as_i64()).unwrap_or(0) * 1000;
        let cand = CandidateMeta {
            title,
            artists: &artists,
            album,
            duration_ms: interval,
        };
        if let Some(score) = score_candidate(&cand, track) {
            ranked.push((score, song_mid));
        }
    }

    ranked.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (score, song_mid) in ranked.into_iter().take(MAX_CANDIDATE_ATTEMPTS) {
        if let Some(lyrics) = qq_download(song_mid) {
            return Some((score, lyrics));
        }
    }
    None
}

fn qq_download(song_mid: &str) -> Option<Lyrics> {
    let url = format!(
        "https://c.y.qq.com/lyric/fcgi-bin/fcg_query_lyric_new.fcg?{}",
        query(&[
            ("songmid", song_mid.to_string()),
            ("format", "json".into()),
            // `nobase64=1` returns plain LRC; fall back to base64 if needed.
            ("nobase64", "1".into()),
            ("g_tk", "5381".into()),
        ])
    );
    let json = get_json(&url, Some("https://y.qq.com/"))?;
    if json.get("retcode").and_then(|v| v.as_i64()).unwrap_or(0) != 0 {
        return None;
    }
    let raw = json.get("lyric")?.as_str()?;
    if let Some(lyrics) = from_lrc(raw) {
        return Some(lyrics);
    }
    let decoded = beautify_core::model::base64::decode(raw)?;
    from_lrc(&String::from_utf8_lossy(&decoded))
}

// ---------------------------------------------------------------------------
// Kugou
// ---------------------------------------------------------------------------

/// Kugou's lyric search returns milliseconds for official entries (e.g. 243905)
/// but seconds for some third-party entries (e.g. 243). Normalize to ms.
fn normalize_kugou_duration_ms(raw: i64) -> i64 {
    if (1..10_000).contains(&raw) {
        raw * 1000
    } else {
        raw.max(0)
    }
}

fn kugou(track: &Track<'_>) -> Option<(i32, Lyrics)> {
    let threshold = high_confidence_score(track);
    let terms = search_terms(track);
    let mut best: Option<(i32, Lyrics)> = None;
    for term in &terms {
        if let Some((score, lyrics)) = kugou_search_by_keyword(term, track) {
            if score >= threshold {
                return Some((score, lyrics));
            }
            if best.as_ref().is_none_or(|(b, _)| score > *b) {
                best = Some((score, lyrics));
            }
        }
    }
    for term in &terms {
        if let Some((score, lyrics)) = kugou_search_by_hash(term, track) {
            if score >= threshold {
                return Some((score, lyrics));
            }
            if best.as_ref().is_none_or(|(b, _)| score > *b) {
                best = Some((score, lyrics));
            }
        }
    }
    best
}

fn kugou_candidates(url: &str) -> Option<Vec<Value>> {
    let json = match get_json(url, None) {
        Some(json) => json,
        None => {
            tracing::debug!(url, "kugou: request failed or was not json");
            return None;
        }
    };
    let candidates = json
        .get("candidates")
        .and_then(|c| c.as_array())
        .cloned()
        .unwrap_or_default();
    tracing::debug!(url, count = candidates.len(), "kugou: candidates");
    Some(candidates)
}

fn kugou_search_by_keyword(keyword: &str, track: &Track<'_>) -> Option<(i32, Lyrics)> {
    let mut params = vec![
        ("ver", "1".into()),
        ("man", "yes".into()),
        ("client", "pc".into()),
        ("keyword", keyword.to_string()),
    ];
    // Never pass `duration=0`: Kugou ranks ~25s ringtones first when asked for
    // duration 0. Omit the parameter when track duration is unknown.
    if track.duration_ms > 0 {
        params.push(("duration", track.duration_ms.to_string()));
    }
    let url = format!("https://lyrics.kugou.com/search?{}", query(&params));
    let candidates = kugou_candidates(&url)?;
    let mut ranked: Vec<(i32, &Value)> = Vec::new();
    for candidate in &candidates {
        let title = candidate.get("song").and_then(|v| v.as_str()).unwrap_or("");
        let artists: Vec<String> = candidate
            .get("singer")
            .and_then(|v| v.as_str())
            .map(split_artists)
            .unwrap_or_default();
        let raw_duration = candidate
            .get("duration")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let duration = normalize_kugou_duration_ms(raw_duration);
        let cand = CandidateMeta {
            title,
            artists: &artists,
            album: "",
            duration_ms: duration,
        };
        if let Some(score) = score_candidate(&cand, track) {
            ranked.push((score, candidate));
        }
    }
    ranked.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (score, candidate) in ranked.into_iter().take(MAX_CANDIDATE_ATTEMPTS) {
        if let Some(lyrics) = kugou_download(candidate) {
            return Some((score, lyrics));
        }
    }
    None
}

/// Resolve the lyric through the song-search index instead of the lyric index.
///
/// `songsearch` needs no special headers and always answers, so it supplies the
/// file hash that the lyric search accepts reliably.
fn kugou_search_by_hash(keyword: &str, track: &Track<'_>) -> Option<(i32, Lyrics)> {
    let url = format!(
        "https://songsearch.kugou.com/song_search_v2?{}",
        query(&[
            ("keyword", keyword.to_string()),
            ("page", "1".into()),
            ("pagesize", "20".into()),
            ("platform", "WebFilter".into()),
            ("filter", "2".into()),
            ("iscorrection", "1".into()),
            ("privilege_filter", "0".into()),
        ])
    );
    let json = match get_json(&url, None) {
        Some(json) => json,
        None => {
            tracing::debug!("kugou: song search failed");
            return None;
        }
    };
    let lists = json
        .get("data")
        .and_then(|d| d.get("lists"))
        .and_then(|l| l.as_array())?;
    tracing::debug!(count = lists.len(), "kugou: song search hits");

    let mut ranked: Vec<(i32, &str)> = Vec::new();
    for song in lists {
        let Some(hash) = song.get("FileHash").and_then(|v| v.as_str()) else {
            continue;
        };
        let title = song.get("SongName").and_then(|v| v.as_str()).unwrap_or("");
        let artists: Vec<String> = song
            .get("SingerName")
            .and_then(|v| v.as_str())
            .map(split_artists)
            .unwrap_or_default();
        let album = song.get("AlbumName").and_then(|v| v.as_str()).unwrap_or("");
        let duration = song.get("Duration").and_then(|v| v.as_i64()).unwrap_or(0) * 1000;
        let cand = CandidateMeta {
            title,
            artists: &artists,
            album,
            duration_ms: duration,
        };
        if let Some(score) = score_candidate(&cand, track) {
            ranked.push((score, hash));
        }
    }

    ranked.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (score, hash) in ranked.into_iter().take(MAX_CANDIDATE_ATTEMPTS) {
        tracing::debug!(hash, "kugou: trying file hash");
        let url = format!(
            "https://lyrics.kugou.com/search?{}",
            query(&[
                ("ver", "1".into()),
                ("man", "yes".into()),
                ("client", "pc".into()),
                ("hash", hash.to_string()),
            ])
        );
        let Some(mut candidates) = kugou_candidates(&url) else {
            continue;
        };
        if track.duration_ms > 0 {
            candidates.sort_by_key(|c| {
                let dur = normalize_kugou_duration_ms(
                    c.get("duration").and_then(|v| v.as_i64()).unwrap_or(0),
                );
                let delta = if dur > 0 {
                    (dur - track.duration_ms).abs()
                } else {
                    i64::MAX / 2
                };
                let kg_score = c.get("score").and_then(|v| v.as_i64()).unwrap_or(0);
                (delta > 5_000, delta, std::cmp::Reverse(kg_score))
            });
        }
        for candidate in candidates.iter().take(2) {
            if let Some(lyrics) = kugou_download(candidate) {
                return Some((score, lyrics));
            }
        }
    }
    None
}

fn kugou_download(candidate: &Value) -> Option<Lyrics> {
    // Kugou is inconsistent about this: `id` arrives as a number in some
    // responses and as a numeric string in others.
    let id = candidate.get("id").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })?;
    let accesskey = candidate.get("accesskey").and_then(|v| v.as_str())?;
    let url = format!(
        "https://lyrics.kugou.com/download?{}",
        query(&[
            ("ver", "1".into()),
            ("client", "pc".into()),
            ("id", id.to_string()),
            ("accesskey", accesskey.to_string()),
            ("fmt", "lrc".into()),
            ("charset", "utf8".into()),
        ])
    );
    let json = get_json(&url, None)?;
    // Kugou hands the LRC back base64-encoded even when asked for utf8.
    let content = json.get("content")?.as_str()?;
    let decoded = beautify_core::model::base64::decode(content)?;
    from_lrc(&String::from_utf8_lossy(&decoded))
}

// ---------------------------------------------------------------------------
// LRCLIB
// ---------------------------------------------------------------------------

fn lrclib_entry_meta(entry: &Value) -> (String, Vec<String>, String, i64) {
    let title = entry
        .get("trackName")
        .or_else(|| entry.get("track_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let artists: Vec<String> = entry
        .get("artistName")
        .or_else(|| entry.get("artist_name"))
        .and_then(|v| v.as_str())
        .map(split_artists)
        .unwrap_or_default();
    let album = entry
        .get("albumName")
        .or_else(|| entry.get("album_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let duration = entry
        .get("duration")
        .and_then(|v| {
            v.as_f64()
                .map(|f| (f * 1000.0).round() as i64)
                .or_else(|| v.as_i64().map(|s| s * 1000))
        })
        .unwrap_or(0);
    (title, artists, album, duration)
}

fn lrclib(track: &Track<'_>) -> Option<(i32, Lyrics)> {
    if track.title.trim().is_empty() {
        return None;
    }
    // `/get` is an exact-match endpoint. The cleaned title goes first for the
    // same reason as the keyword searches; the raw title retries.
    let cleaned = clean_title(track.title);
    for title in [cleaned.as_str(), track.title.trim()] {
        if title.is_empty() {
            continue;
        }
        let mut params = vec![("track_name", title.to_string())];
        if !track.artist.trim().is_empty() {
            params.push(("artist_name", track.artist.trim().to_string()));
        }
        if track.duration_ms > 0 {
            params.push(("duration", (track.duration_ms / 1000).to_string()));
        }
        let url = format!("https://lrclib.net/api/get?{}", query(&params));
        if let Some(json) = get_json(&url, None) {
            if let Some(lyrics) = json
                .get("syncedLyrics")
                .and_then(|v| v.as_str())
                .and_then(from_lrc)
            {
                let (ct, cars, cal, cdur) = lrclib_entry_meta(&json);
                let score = if ct.is_empty() {
                    high_confidence_score(track)
                } else {
                    score_candidate(
                        &CandidateMeta {
                            title: &ct,
                            artists: &cars,
                            album: &cal,
                            duration_ms: cdur,
                        },
                        track,
                    )
                    .unwrap_or_else(|| high_confidence_score(track))
                };
                return Some((score, lyrics));
            }
        }
    }

    // `/search` is fuzzy. Score what comes back — the list is unordered with
    // respect to covers, and entries carry the names and duration needed to
    // tell the original apart.
    let url = format!(
        "https://lrclib.net/api/search?{}",
        query(&[("q", search_term(track))])
    );
    let json = get_json(&url, None)?;
    let entries = json.as_array()?;
    let mut ranked: Vec<(i32, &str)> = Vec::new();
    for entry in entries {
        let Some(text) = entry.get("syncedLyrics").and_then(|v| v.as_str()) else {
            continue;
        };
        let (title, artists, album, duration) = lrclib_entry_meta(entry);
        let cand = CandidateMeta {
            title: &title,
            artists: &artists,
            album: &album,
            duration_ms: duration,
        };
        if let Some(score) = score_candidate(&cand, track) {
            ranked.push((score, text));
        }
    }
    ranked.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (score, text) in ranked.into_iter().take(MAX_CANDIDATE_ATTEMPTS) {
        if let Some(lyrics) = from_lrc(text) {
            return Some((score, lyrics));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_track<'a>(
        title: &'a str,
        artist: &'a str,
        album: &'a str,
        duration_ms: i64,
    ) -> Track<'a> {
        Track {
            title,
            artist,
            album,
            source_app: "",
            duration_ms,
        }
    }

    fn score(
        cand_title: &str,
        cand_artists: &[String],
        cand_album: &str,
        cand_dur: i64,
        track: &Track<'_>,
    ) -> Option<i32> {
        score_candidate(
            &CandidateMeta {
                title: cand_title,
                artists: cand_artists,
                album: cand_album,
                duration_ms: cand_dur,
            },
            track,
        )
    }

    #[test]
    fn normalize_key_folds_traditional_chinese_and_fullwidth() {
        assert_eq!(normalize_key("周杰倫"), normalize_key("周杰伦"));
        assert_eq!(normalize_key("海闊天空"), normalize_key("海阔天空"));
        assert_eq!(normalize_key("Ｈｅｌｌｏ，Ｗｏｒｌｄ！"), "helloworld");
    }

    #[test]
    fn clean_title_strips_decoration_but_not_real_titles() {
        assert_eq!(clean_title("晴天 (Official MV)"), "晴天");
        assert_eq!(clean_title("Song [HD Lyrics]"), "Song");
        assert_eq!(clean_title("夜曲【字幕版】"), "夜曲");
        assert_eq!(clean_title("Song - Official Music Video"), "Song");
        // An annotation is stripped only when the tail carries one of the
        // known words — a genuine two-part title keeps its tail.
        assert_eq!(clean_title("爱 - Love"), "爱 - Love");
        // Everything stripped degenerates back to the raw title.
        assert_eq!(clean_title("(())"), "(())");
        // Annotation words embedded inside real words must not strip legitimate titles.
        assert_eq!(clean_title("Discovery - Recovery"), "Discovery - Recovery");
        assert_eq!(
            clean_title("Night - Alive Forever"),
            "Night - Alive Forever"
        );
    }

    #[test]
    fn split_artists_covers_the_separators_gmtc_uses() {
        assert_eq!(split_artists("周杰伦 / 费玉清"), vec!["周杰伦", "费玉清"]);
        assert_eq!(split_artists("A、B，C"), vec!["A", "B", "C"]);
        assert_eq!(split_artists("D feat. E"), vec!["D"]);
        assert_eq!(split_artists("Solo"), vec!["Solo"]);
    }

    #[test]
    fn scoring_rejects_covers_and_wrong_artists() {
        let track = mk_track("晴天", "周杰伦", "叶惠美", 269_000);
        // Real NetEase cover hits returned when NetEase lacks Jay Chou copyright.
        assert!(score(
            "晴天 (原唱 周杰伦)",
            &["RyaVocal".into()],
            "",
            270_738,
            &track
        )
        .is_none());
        assert!(score("晴天", &["Jay".into()], "", 112_373, &track).is_none());
        assert!(score("晴天", &["舟子".into()], "", 252_760, &track).is_none());
        assert!(score(
            "晴天 (钢琴版) [原唱: 周杰伦]",
            &["纪钧瀚".into()],
            "",
            238_098,
            &track
        )
        .is_none());

        // Official QQ Music studio hit passes with a high score.
        let official = score("晴天", &["周杰伦".into()], "叶惠美", 269_000, &track)
            .expect("official track must pass");
        assert!(official >= 100, "official score = {official}");
    }

    #[test]
    fn scoring_prefers_the_original_over_covers_and_live_cuts() {
        let track = mk_track("海阔天空 (Live)", "Beyond", "", 326_000);
        let original = score("海阔天空", &["Beyond".into()], "", 325_000, &track)
            .expect("matching duration original passes");
        let cover = score("海阔天空", &["Someone Else".into()], "", 325_000, &track);
        let live_long = score("海阔天空 (Live)", &["Beyond".into()], "", 400_000, &track);
        assert!(cover.is_none(), "cover must be rejected: {cover:?}");
        assert!(
            live_long.map(|s| s < original).unwrap_or(true),
            "a live cut 74s longer must not outrank the matching take"
        );
    }

    #[test]
    fn scoring_matches_traditional_chinese_and_cross_language_alias_with_album() {
        let trad_track = mk_track("海闊天空", "Beyond", "", 326_000);
        assert!(score("海阔天空", &["Beyond".into()], "", 325_000, &trad_track).is_some());

        let spotify_track = mk_track("晴天", "Jay Chou", "叶惠美", 269_000);
        assert!(score(
            "晴天",
            &["周杰伦".into()],
            "叶惠美",
            269_000,
            &spotify_track
        )
        .is_some());
    }

    #[test]
    fn scoring_needs_no_duration_when_the_track_has_none() {
        let track = mk_track("Song", "", "", 0);
        let scored = score("Song", &["Anyone".into()], "", 0, &track);
        assert_eq!(scored, Some(45));

        // When track duration is unknown, full-length songs must outrank <60s ringtones.
        let zh = mk_track("海阔天空", "Beyond", "", 0);
        let ringtone = score("海阔天空", &["Beyond".into()], "", 25_000, &zh).unwrap();
        let full = score("海阔天空", &["Beyond".into()], "", 322_000, &zh).unwrap();
        assert!(full > ringtone, "full={full} ringtone={ringtone}");
    }

    #[test]
    fn auto_order_prioritizes_active_player() {
        let qq = Track {
            source_app: "QQMusic.exe",
            ..mk_track("像风一样", "薛之谦", "", 255_000)
        };
        assert_eq!(auto_order(&qq)[0], Provider::Qq);

        let netease = Track {
            source_app: "cloudmusic.exe",
            ..mk_track("像风一样", "薛之谦", "", 255_000)
        };
        assert_eq!(auto_order(&netease)[0], Provider::Netease);

        let kugou = Track {
            source_app: "KuGou.exe",
            ..mk_track("像风一样", "薛之谦", "", 255_000)
        };
        assert_eq!(auto_order(&kugou)[0], Provider::Kugou);

        let spotify_en = Track {
            source_app: "Spotify.exe",
            ..mk_track("Yellow", "Coldplay", "", 267_000)
        };
        assert_eq!(auto_order(&spotify_en)[0], Provider::Lrclib);

        let spotify_zh = Track {
            source_app: "Spotify.exe",
            ..mk_track("晴天", "周杰伦", "", 269_000)
        };
        assert_eq!(auto_order(&spotify_zh)[0], Provider::Qq);
    }

    #[test]
    fn every_provider_has_a_stable_id_and_a_fallback_chain() {
        let mut ids: Vec<&str> = Provider::ALL.iter().map(|p| p.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), Provider::ALL.len(), "ids must be unique");

        for provider in Provider::ALL {
            assert!(!provider.label().is_empty());
            assert!(
                !provider.fallbacks().contains(&provider),
                "{} must not fall back to itself",
                provider.id()
            );
        }
    }

    #[test]
    fn the_search_term_omits_a_missing_artist() {
        let track = mk_track("Song", "", "", 0);
        assert_eq!(search_term(&track), "Song");
        let track = mk_track("Song", "Artist", "", 0);
        assert_eq!(search_term(&track), "Song Artist");
    }

    #[test]
    fn search_terms_put_the_cleaned_title_first_and_keep_the_raw_one() {
        let track = mk_track("晴天 (Official MV)", "周杰伦", "", 0);
        let terms = search_terms(&track);
        assert_eq!(terms.first().map(String::as_str), Some("晴天 周杰伦"));
        assert!(
            terms.iter().any(|term| term.contains("晴天 (Official MV)")),
            "the raw title must be retried: {terms:?}"
        );
    }

    #[test]
    fn a_parse_failure_or_stub_is_not_mistaken_for_a_hit() {
        assert!(from_lrc("").is_none());
        assert!(from_lrc("<html>error</html>").is_none());
        assert!(from_lrc("[00:00.00]纯音乐，请欣赏").is_none());
        assert!(from_lrc("[00:00.00]作词 : 周杰伦\n[00:01.00]作曲 : 周杰伦").is_none());
        assert!(from_lrc("[00:01.00]故事的小黄花").is_some());
    }

    #[test]
    fn query_encoding_escapes_reserved_characters() {
        let encoded = query(&[("s", "A & B".to_string()), ("type", "1".into())]);
        assert_eq!(encoded, "s=A%20%26%20B&type=1");
    }

    #[test]
    fn self_titled_covers_and_fan_accounts_are_rejected() {
        // Real regression: NetEase returned DeeZoo's self-titled cover (242.9s)
        // and QQ returned Pakway's Cantonese cover (242s) for `兜圈 - 大柯` (243s).
        let da_ke = mk_track("兜圈", "大柯", "兜圈", 243_000);
        assert!(score("兜圈", &["DeeZoo".into()], "兜圈", 242_934, &da_ke).is_none());
        assert!(score(
            "兜圈",
            &["Pakway".into()],
            "兜圈（粤语版）",
            242_000,
            &da_ke
        )
        .is_none());
        let da_ke_official = score("兜圈", &["大柯".into()], "兜圈", 243_000, &da_ke).unwrap();
        assert!(da_ke_official >= high_confidence_score(&da_ke));

        // Real regression: NetEase returned fan account `林宥嘉的小迷弟` and
        // multi-artist cover `陈布灵/陳信延/林宥嘉` for `兜圈 - 林宥嘉`.
        let yoga = mk_track("兜圈", "林宥嘉", "必娶女人 电视原声带", 245_000);
        assert!(score("兜圈", &["林宥嘉的小迷弟".into()], "兜圈", 232_839, &yoga).is_none());
        assert!(score(
            "兜圈",
            &["陈布灵".into(), "陳信延".into(), "林宥嘉".into()],
            "兜圈",
            261_967,
            &yoga
        )
        .is_none());

        // Real regression: same-script wrong singer on self-titled single.
        let wang = mk_track("倘若你爱一人", "王唯旖", "倘若你爱一人", 237_631);
        assert!(score(
            "倘若你爱一人",
            &["杨瑶瑶".into()],
            "倘若你爱一人",
            237_000,
            &wang
        )
        .is_none());

        // Solo studio version must clearly outrank duet/chorus variants.
        let stefanie = mk_track("样子", "孙燕姿", "样子", 246_000);
        let solo = score("样子", &["孙燕姿".into()], "样子", 246_000, &stefanie).unwrap();
        let duet = score(
            "样子 (合唱版)",
            &["孙燕姿".into(), "杨紫".into()],
            "样子 (合唱版)",
            246_000,
            &stefanie,
        )
        .unwrap();
        assert!(solo > duet + 20, "solo={solo} duet={duet}");

        // Short CJK titles must not match unrelated longer titles via prefix.
        let short = mk_track("爱情", "陈奕迅", "", 240_000);
        assert!(score("爱情转移", &["陈奕迅".into()], "认了吧", 255_000, &short).is_none());

        // `翻自` cover marker must be rejected.
        let amei = mk_track("缓缓", "张惠妹", "缓缓", 227_000);
        assert!(score(
            "缓缓（翻自 张惠妹）",
            &["小也".into()],
            "缓缓",
            227_345,
            &amei
        )
        .is_none());
    }

    #[test]
    fn artist_aliases_handle_bilingual_and_bracketed_names_without_false_substrings() {
        assert!(artist_names_match("周杰伦", "周杰伦 (Jay Chou)"));
        assert!(artist_names_match("Jay Chou", "周杰伦 (Jay Chou)"));
        assert!(artist_names_match("Ella陈嘉桦", "陈嘉桦"));
        assert!(artist_names_match("藤原聡 (ふじはら さとし)", "藤原聡"));
        assert!(!artist_names_match("林宥嘉", "林宥嘉的小迷弟"));
        assert!(!artist_names_match("Jay", "Jay Chou"));
    }

    #[test]
    fn kugou_duration_unit_is_normalized_to_milliseconds() {
        assert_eq!(normalize_kugou_duration_ms(243), 243_000);
        assert_eq!(normalize_kugou_duration_ms(243_905), 243_905);
        assert_eq!(normalize_kugou_duration_ms(0), 0);
    }

    #[test]
    fn multi_artist_search_terms_include_first_artist_before_artistless_retry() {
        let track = mk_track("你被写在我的歌里", "苏打绿 / Ella陈嘉桦", "", 275_000);
        let terms = search_terms(&track);
        assert_eq!(terms[0], "你被写在我的歌里 苏打绿 / Ella陈嘉桦");
        assert_eq!(terms[1], "你被写在我的歌里 苏打绿");
        assert_eq!(terms[2], "你被写在我的歌里");
    }
}
