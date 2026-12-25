//! Shared fault-tolerant tag matching and normalization layer for Ptilo and Skwir.
//!
//! Zero external dependencies so both Ptilo and offline Skwir builds share one
//! deterministic, fast matching stack:
//! 1. Canonical normalization (full-width -> half-width, lowercase, separator folding,
//!    Traditional -> Simplified Chinese).
//! 2. Exact / prefix / substring scoring.
//! 3. Unicode-aware fuzzy subsequence scoring (e.g. `hmiku` -> `hatsune_miku`,
//!    `蔚档` -> `蔚蓝档案`).
//! 4. Bounded Damerau-Levenshtein edit-distance typo tolerance (transpositions,
//!    insertions, deletions, substitutions, e.g. `hatsune_mkui`, `voclaoid`).

use std::cmp::Ordering;

/// Match tier ordered from strongest to weakest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchKind {
    Typo = 1,
    Subsequence = 2,
    Substring = 3,
    Prefix = 4,
    Exact = 5,
}

/// Composite match score (higher is better).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatchScore {
    pub kind: MatchKind,
    pub score: i32,
}

impl Ord for MatchScore {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| self.kind.cmp(&other.kind))
    }
}

impl PartialOrd for MatchScore {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Normalize text for fault-tolerant matching:
/// - full-width ASCII / CJK brackets / ideographic space -> half-width
/// - lowercase
/// - `_`, `-`, `/` -> single space (collapsed)
/// - Traditional Chinese -> Simplified Chinese (built-in table)
pub fn normalize_for_match(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for raw_ch in input.chars() {
        let ch = fold_fullwidth(raw_ch);
        let ch = trad_to_simp(ch);
        if ch.is_whitespace() || matches!(ch, '_' | '-' | '/') {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        prev_space = false;
        for lower in ch.to_lowercase() {
            out.push(lower);
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Convert Traditional Chinese characters to Simplified Chinese without altering
/// separators or case (useful for SQLite `LIKE` / `FTS5` recall variants).
pub fn to_simplified(input: &str) -> String {
    input.chars().map(trad_to_simp).collect()
}

fn fold_fullwidth(ch: char) -> char {
    match ch {
        '\u{3000}' => ' ',
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
        '【' | '「' => '[',
        '】' | '」' => ']',
        '。' => '.',
        '・' | '·' => ' ',
        _ => ch,
    }
}

/// Score a normalized `query_norm` against a normalized `candidate_norm`.
/// Both arguments should already be produced by [`normalize_for_match`].
pub fn score_match_normalized(query_norm: &str, candidate_norm: &str) -> Option<MatchScore> {
    if query_norm.is_empty() || candidate_norm.is_empty() {
        return None;
    }

    if candidate_norm == query_norm {
        return Some(MatchScore {
            kind: MatchKind::Exact,
            score: 1000,
        });
    }

    if candidate_norm.starts_with(query_norm) {
        let len_penalty = (candidate_norm.chars().count() as i32
            - query_norm.chars().count() as i32)
            .clamp(0, 120);
        return Some(MatchScore {
            kind: MatchKind::Prefix,
            score: 880 - len_penalty,
        });
    }

    // Check individual space-separated tokens for exact/prefix match before generic substring.
    let mut best_token_score: Option<MatchScore> = None;
    for token in candidate_norm.split(' ').filter(|t| !t.is_empty()) {
        if token == query_norm {
            let s = MatchScore {
                kind: MatchKind::Prefix,
                score: 840,
            };
            if best_token_score.is_none_or(|prev| s > prev) {
                best_token_score = Some(s);
            }
        } else if token.starts_with(query_norm) {
            let penalty = (token.chars().count() as i32 - query_norm.chars().count() as i32)
                .clamp(0, 80);
            let s = MatchScore {
                kind: MatchKind::Prefix,
                score: 790 - penalty,
            };
            if best_token_score.is_none_or(|prev| s > prev) {
                best_token_score = Some(s);
            }
        }
    }
    if best_token_score.is_some() {
        return best_token_score;
    }

    // Substring (infix) match — essential for CJK ("阿比" -> "阿比盖尔", "档案" -> "蔚蓝档案").
    if let Some(byte_pos) = candidate_norm.find(query_norm) {
        let char_pos = candidate_norm[..byte_pos].chars().count() as i32;
        let len_penalty = (candidate_norm.chars().count() as i32
            - query_norm.chars().count() as i32)
            .clamp(0, 80);
        return Some(MatchScore {
            kind: MatchKind::Substring,
            score: (700 - char_pos * 4 - len_penalty).max(600),
        });
    }

    let q_chars: Vec<char> = query_norm.chars().collect();
    let q_len = q_chars.len();

    // Fuzzy subsequence match for queries >= 2 chars (e.g. `hmiku` -> `hatsune miku`,
    // `蔚档` -> `蔚蓝档案`).
    if q_len >= 2
        && let Some(sub_score) = subsequence_score_chars(&q_chars, candidate_norm)
    {
        return Some(MatchScore {
            kind: MatchKind::Subsequence,
            score: sub_score,
        });
    }

    // Typo tolerance via bounded Damerau-Levenshtein for queries >= 3 chars
    // (or >= 2 CJK chars).
    let max_dist = max_typo_distance(&q_chars);
    if max_dist > 0 {
        let mut best_dist: Option<usize> = None;
        if let Some(d) = damerau_levenshtein_chars(&q_chars, candidate_norm, max_dist) {
            best_dist = Some(d);
        }
        // Also compare against each space-separated token (and stripped parentheticals)
        // so `mkui` matches `hatsune miku` or `abigail (fate)`.
        for token in candidate_norm
            .split(|c: char| c == ' ' || c == '(' || c == ')' || c == ':')
            .filter(|t| !t.is_empty())
        {
            if let Some(d) = damerau_levenshtein_chars(&q_chars, token, max_dist) {
                best_dist = Some(best_dist.map_or(d, |prev| prev.min(d)));
            }
        }
        if let Some(d) = best_dist {
            let base = if d == 1 { 360 } else { 260 };
            let len_penalty = (candidate_norm.chars().count() as i32 - q_len as i32)
                .abs()
                .clamp(0, 40);
            return Some(MatchScore {
                kind: MatchKind::Typo,
                score: (base - len_penalty).max(200),
            });
        }
    }

    None
}

/// Convenience helper that normalizes both `query` and `candidate` before scoring.
pub fn score_match(query: &str, candidate: &str) -> Option<MatchScore> {
    let q = normalize_for_match(query);
    let c = normalize_for_match(candidate);
    score_match_normalized(&q, &c)
}

/// Score a normalized query against multiple raw candidate strings and return the best score.
pub fn score_best<'a>(
    query_norm: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<MatchScore> {
    let mut best: Option<MatchScore> = None;
    for raw in candidates {
        if raw.trim().is_empty() {
            continue;
        }
        let norm = normalize_for_match(raw);
        if let Some(score) = score_match_normalized(query_norm, &norm)
            && best.is_none_or(|prev| score > prev)
        {
            best = Some(score);
            if score.kind == MatchKind::Exact {
                break;
            }
        }
    }
    best
}

fn max_typo_distance(q_chars: &[char]) -> usize {
    let len = q_chars.len();
    let has_cjk = q_chars.iter().any(|c| is_cjk(*c));
    if has_cjk {
        match len {
            0..=1 => 0,
            2..=4 => 1,
            _ => 2,
        }
    } else {
        match len {
            0..=2 => 0,
            3..=5 => 1,
            _ => 2,
        }
    }
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x3040..=0x30FF
    )
}

/// Unicode-aware fuzzy subsequence matcher.
/// Returns a score in `400..=595` when every non-space character in `q_chars`
/// appears in order inside `target_norm`.
fn subsequence_score_chars(q_chars: &[char], target_norm: &str) -> Option<i32> {
    let q: Vec<char> = q_chars.iter().copied().filter(|c| *c != ' ').collect();
    if q.is_empty() {
        return None;
    }
    let t: Vec<char> = target_norm.chars().collect();
    if q.len() > t.len() {
        return None;
    }

    let mut qi = 0usize;
    let mut prev_match: Option<usize> = None;
    let mut first_match = 0usize;
    let mut bonus = 0i32;
    let mut gaps = 0i32;

    for (ti, &tc) in t.iter().enumerate() {
        if tc == q[qi] {
            if qi == 0 {
                first_match = ti;
            }
            if ti == 0 {
                bonus += 24;
            } else if matches!(t[ti - 1], ' ' | '(' | ':' | '[') {
                bonus += 18;
            }
            if let Some(prev) = prev_match {
                if ti == prev + 1 {
                    bonus += 14;
                } else {
                    gaps += (ti - prev - 1) as i32;
                }
            }
            prev_match = Some(ti);
            qi += 1;
            if qi == q.len() {
                break;
            }
        }
    }

    if qi != q.len() {
        return None;
    }

    // Reject overly sparse matches on very long strings (e.g. 2 ASCII chars spread 40 chars apart).
    let span = prev_match.unwrap_or(0).saturating_sub(first_match) + 1;
    if q.len() <= 2 && span > 10 && !q.iter().any(|c| is_cjk(*c)) {
        return None;
    }

    let raw = 470 + bonus - gaps * 3 - (first_match as i32 * 2) - ((t.len() - q.len()) as i32);
    Some(raw.clamp(400, 595))
}

/// Bounded Optimal String Alignment (Damerau-Levenshtein) distance with early exit.
pub fn damerau_levenshtein(a: &str, b: &str, max_dist: usize) -> Option<usize> {
    let a_chars: Vec<char> = a.chars().collect();
    damerau_levenshtein_chars(&a_chars, b, max_dist)
}

fn damerau_levenshtein_chars(a: &[char], b_str: &str, max_dist: usize) -> Option<usize> {
    let b: Vec<char> = b_str.chars().collect();
    let m = a.len();
    let n = b.len();
    if m.abs_diff(n) > max_dist {
        return None;
    }
    if m == 0 {
        return (n <= max_dist).then_some(n);
    }
    if n == 0 {
        return (m <= max_dist).then_some(m);
    }

    let mut prev2 = vec![0usize; n + 1];
    let mut prev1: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];

    for i in 1..=m {
        curr[0] = i;
        let mut row_min = curr[0];
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut val = (prev1[j] + 1)
                .min(curr[j - 1] + 1)
                .min(prev1[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                val = val.min(prev2[j - 2] + 1);
            }
            curr[j] = val;
            if val < row_min {
                row_min = val;
            }
        }
        if row_min > max_dist {
            return None;
        }
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut curr);
    }

    let dist = prev1[n];
    (dist <= max_dist).then_some(dist)
}

/// Build a SQLite `LIKE` pattern for subsequence recall (e.g. `"hmiku"` -> `"%h%m%i%k%u%"`).
/// Returns `None` for 1-char or overly long queries to avoid degenerate table scans.
pub fn build_subsequence_like_pattern(query_norm: &str) -> Option<String> {
    let chars: Vec<char> = query_norm
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '%' && *c != '_')
        .collect();
    if chars.len() < 2 || chars.len() > 12 {
        return None;
    }
    let mut out = String::with_capacity(chars.len() * 2 + 1);
    out.push('%');
    for ch in chars {
        out.push(ch);
        out.push('%');
    }
    Some(out)
}

/// Build bounded SQLite `LIKE` fallback patterns for typo recall (e.g. `"hatsune mkui"` ->
/// `"%hatsune%"`, `"%hat%"`, `"%kui%"`).
pub fn build_typo_like_patterns(query_norm: &str) -> Vec<String> {
    let mut patterns = Vec::new();
    let push_unique = |patterns: &mut Vec<String>, pat: String| {
        if !patterns.contains(&pat) {
            patterns.push(pat);
        }
    };

    for token in query_norm.split(' ').filter(|t| !t.is_empty()) {
        let chars: Vec<char> = token
            .chars()
            .filter(|c| *c != '%' && *c != '_')
            .collect();
        let len = chars.len();
        if len >= 6 {
            let pfx: String = chars[..3].iter().collect();
            let sfx: String = chars[len - 3..].iter().collect();
            push_unique(&mut patterns, format!("%{pfx}%"));
            push_unique(&mut patterns, format!("%{sfx}%"));
        } else if len >= 3 {
            let pfx: String = chars[..2].iter().collect();
            let sfx: String = chars[len - 2..].iter().collect();
            push_unique(&mut patterns, format!("%{pfx}%"));
            push_unique(&mut patterns, format!("%{sfx}%"));
        } else if len == 2 && chars.iter().any(|c| is_cjk(*c)) {
            push_unique(&mut patterns, format!("%{}%", chars[0]));
            push_unique(&mut patterns, format!("%{}%", chars[1]));
        }
        if patterns.len() >= 6 {
            break;
        }
    }
    patterns
}

/// Map a single Traditional Chinese character to Simplified Chinese via binary search.
pub fn trad_to_simp(ch: char) -> char {
    match TRAD_TO_SIMP.binary_search_by_key(&ch, |&(t, _)| t) {
        Ok(idx) => TRAD_TO_SIMP[idx].1,
        Err(_) => ch,
    }
}

/// Curated Traditional -> Simplified Chinese mapping sorted strictly by Traditional code point.
/// Covers high-frequency ACG/booru/character/parody/general CJK terms (e.g. 蔚藍檔案 -> 蔚蓝档案,
/// 艦隊收藏 -> 舰队收藏, 魔法少女 -> 魔法少女, 東方 -> 东方, 雙馬尾 -> 双马尾, 黑絲 -> 黑丝).
const TRAD_TO_SIMP: &[(char, char)] = &[
    ('丟', '丢'),
    ('亂', '乱'),
    ('亞', '亚'),
    ('來', '来'),
    ('倉', '仓'),
    ('個', '个'),
    ('倫', '伦'),
    ('偉', '伟'),
    ('偽', '伪'),
    ('傑', '杰'),
    ('傘', '伞'),
    ('備', '备'),
    ('傳', '传'),
    ('傷', '伤'),
    ('僅', '仅'),
    ('價', '价'),
    ('儀', '仪'),
    ('億', '亿'),
    ('優', '优'),
    ('兒', '儿'),
    ('內', '内'),
    ('兩', '两'),
    ('凍', '冻'),
    ('凜', '凛'),
    ('凱', '凯'),
    ('別', '别'),
    ('刪', '删'),
    ('則', '则'),
    ('創', '创'),
    ('劃', '划'),
    ('劇', '剧'),
    ('劉', '刘'),
    ('劍', '剑'),
    ('劑', '剂'),
    ('動', '动'),
    ('務', '务'),
    ('勝', '胜'),
    ('勞', '劳'),
    ('勢', '势'),
    ('勵', '励'),
    ('區', '区'),
    ('協', '协'),
    ('卻', '却'),
    ('厭', '厌'),
    ('厲', '厉'),
    ('參', '参'),
    ('叢', '丛'),
    ('吳', '吴'),
    ('員', '员'),
    ('問', '问'),
    ('啟', '启'),
    ('喚', '唤'),
    ('喪', '丧'),
    ('喬', '乔'),
    ('單', '单'),
    ('嘆', '叹'),
    ('嚴', '严'),
    ('國', '国'),
    ('圍', '围'),
    ('園', '园'),
    ('圓', '圆'),
    ('圖', '图'),
    ('團', '团'),
    ('堅', '坚'),
    ('場', '场'),
    ('塊', '块'),
    ('塗', '涂'),
    ('塵', '尘'),
    ('墮', '堕'),
    ('壓', '压'),
    ('壞', '坏'),
    ('夠', '够'),
    ('夢', '梦'),
    ('夾', '夹'),
    ('奧', '奥'),
    ('奪', '夺'),
    ('奮', '奋'),
    ('妝', '妆'),
    ('婦', '妇'),
    ('媽', '妈'),
    ('嬌', '娇'),
    ('孫', '孙'),
    ('學', '学'),
    ('實', '实'),
    ('寧', '宁'),
    ('審', '审'),
    ('寫', '写'),
    ('寬', '宽'),
    ('寵', '宠'),
    ('寶', '宝'),
    ('將', '将'),
    ('專', '专'),
    ('尋', '寻'),
    ('對', '对'),
    ('導', '导'),
    ('層', '层'),
    ('屬', '属'),
    ('島', '岛'),
    ('峽', '峡'),
    ('嶺', '岭'),
    ('嶽', '岳'),
    ('巔', '巅'),
    ('帥', '帅'),
    ('師', '师'),
    ('帳', '帐'),
    ('帶', '带'),
    ('幀', '帧'),
    ('幣', '币'),
    ('幫', '帮'),
    ('幾', '几'),
    ('庫', '库'),
    ('廠', '厂'),
    ('廢', '废'),
    ('廣', '广'),
    ('廳', '厅'),
    ('張', '张'),
    ('強', '强'),
    ('彈', '弹'),
    ('彌', '弥'),
    ('彎', '弯'),
    ('徑', '径'),
    ('從', '从'),
    ('復', '复'),
    ('徹', '彻'),
    ('悶', '闷'),
    ('惡', '恶'),
    ('惱', '恼'),
    ('愛', '爱'),
    ('態', '态'),
    ('慘', '惨'),
    ('慣', '惯'),
    ('慶', '庆'),
    ('憂', '忧'),
    ('憑', '凭'),
    ('憲', '宪'),
    ('憶', '忆'),
    ('應', '应'),
    ('懷', '怀'),
    ('戀', '恋'),
    ('戰', '战'),
    ('戲', '戏'),
    ('戶', '户'),
    ('擁', '拥'),
    ('擇', '择'),
    ('擊', '击'),
    ('擋', '挡'),
    ('擔', '担'),
    ('據', '据'),
    ('擠', '挤'),
    ('擬', '拟'),
    ('擴', '扩'),
    ('擺', '摆'),
    ('擾', '扰'),
    ('攝', '摄'),
    ('敗', '败'),
    ('敘', '叙'),
    ('敵', '敌'),
    ('數', '数'),
    ('斂', '敛'),
    ('斷', '断'),
    ('時', '时'),
    ('晝', '昼'),
    ('暈', '晕'),
    ('暉', '晖'),
    ('暫', '暂'),
    ('曆', '历'),
    ('曉', '晓'),
    ('書', '书'),
    ('會', '会'),
    ('朧', '胧'),
    ('東', '东'),
    ('條', '条'),
    ('棄', '弃'),
    ('楊', '杨'),
    ('楓', '枫'),
    ('業', '业'),
    ('極', '极'),
    ('榮', '荣'),
    ('構', '构'),
    ('槍', '枪'),
    ('樂', '乐'),
    ('樓', '楼'),
    ('標', '标'),
    ('樣', '样'),
    ('樹', '树'),
    ('橋', '桥'),
    ('機', '机'),
    ('檔', '档'),
    ('檢', '检'),
    ('櫻', '樱'),
    ('欄', '栏'),
    ('權', '权'),
    ('歐', '欧'),
    ('歡', '欢'),
    ('歲', '岁'),
    ('歷', '历'),
    ('歸', '归'),
    ('殘', '残'),
    ('殲', '歼'),
    ('殺', '杀'),
    ('毀', '毁'),
    ('氣', '气'),
    ('氫', '氢'),
    ('決', '决'),
    ('況', '况'),
    ('涼', '凉'),
    ('淨', '净'),
    ('減', '减'),
    ('湯', '汤'),
    ('溝', '沟'),
    ('溫', '温'),
    ('滅', '灭'),
    ('滿', '满'),
    ('漁', '渔'),
    ('漢', '汉'),
    ('漸', '渐'),
    ('潔', '洁'),
    ('潛', '潜'),
    ('澤', '泽'),
    ('濃', '浓'),
    ('濕', '湿'),
    ('濟', '济'),
    ('濤', '涛'),
    ('濫', '滥'),
    ('濱', '滨'),
    ('瀉', '泻'),
    ('瀏', '浏'),
    ('瀧', '泷'),
    ('瀨', '濑'),
    ('災', '灾'),
    ('為', '为'),
    ('烏', '乌'),
    ('無', '无'),
    ('煉', '炼'),
    ('煙', '烟'),
    ('煩', '烦'),
    ('熱', '热'),
    ('燈', '灯'),
    ('燒', '烧'),
    ('燙', '烫'),
    ('營', '营'),
    ('燦', '灿'),
    ('燭', '烛'),
    ('爭', '争'),
    ('爺', '爷'),
    ('爾', '尔'),
    ('牆', '墙'),
    ('牽', '牵'),
    ('犧', '牺'),
    ('狀', '状'),
    ('猶', '犹'),
    ('獄', '狱'),
    ('獅', '狮'),
    ('獎', '奖'),
    ('獨', '独'),
    ('獵', '猎'),
    ('獸', '兽'),
    ('獻', '献'),
    ('現', '现'),
    ('瑪', '玛'),
    ('環', '环'),
    ('瓊', '琼'),
    ('產', '产'),
    ('畢', '毕'),
    ('畫', '画'),
    ('異', '异'),
    ('當', '当'),
    ('疊', '叠'),
    ('療', '疗'),
    ('發', '发'),
    ('皺', '皱'),
    ('盡', '尽'),
    ('監', '监'),
    ('盤', '盘'),
    ('盧', '卢'),
    ('眾', '众'),
    ('睜', '睁'),
    ('瞞', '瞒'),
    ('矚', '瞩'),
    ('矯', '矫'),
    ('確', '确'),
    ('碼', '码'),
    ('礙', '碍'),
    ('礦', '矿'),
    ('禍', '祸'),
    ('禦', '御'),
    ('禪', '禅'),
    ('禮', '礼'),
    ('種', '种'),
    ('稱', '称'),
    ('積', '积'),
    ('穩', '稳'),
    ('窮', '穷'),
    ('窺', '窥'),
    ('竅', '窍'),
    ('競', '竞'),
    ('筆', '笔'),
    ('筍', '笋'),
    ('節', '节'),
    ('範', '范'),
    ('築', '筑'),
    ('簡', '简'),
    ('簽', '签'),
    ('籃', '篮'),
    ('籌', '筹'),
    ('籠', '笼'),
    ('紅', '红'),
    ('紋', '纹'),
    ('納', '纳'),
    ('純', '纯'),
    ('紙', '纸'),
    ('級', '级'),
    ('紛', '纷'),
    ('紡', '纺'),
    ('細', '细'),
    ('紳', '绅'),
    ('紹', '绍'),
    ('終', '终'),
    ('組', '组'),
    ('結', '结'),
    ('絕', '绝'),
    ('絞', '绞'),
    ('絡', '络'),
    ('給', '给'),
    ('絨', '绒'),
    ('統', '统'),
    ('絲', '丝'),
    ('經', '经'),
    ('綠', '绿'),
    ('維', '维'),
    ('綱', '纲'),
    ('網', '网'),
    ('綴', '缀'),
    ('緊', '紧'),
    ('緒', '绪'),
    ('線', '线'),
    ('緣', '缘'),
    ('編', '编'),
    ('緩', '缓'),
    ('緬', '缅'),
    ('練', '练'),
    ('縛', '缚'),
    ('縫', '缝'),
    ('縮', '缩'),
    ('縱', '纵'),
    ('總', '总'),
    ('績', '绩'),
    ('織', '织'),
    ('繞', '绕'),
    ('繪', '绘'),
    ('繼', '继'),
    ('續', '续'),
    ('纏', '缠'),
    ('纓', '缨'),
    ('纖', '纤'),
    ('罰', '罚'),
    ('罵', '骂'),
    ('罷', '罢'),
    ('羅', '罗'),
    ('羈', '羁'),
    ('義', '义'),
    ('習', '习'),
    ('聖', '圣'),
    ('聞', '闻'),
    ('聯', '联'),
    ('聰', '聪'),
    ('聲', '声'),
    ('職', '职'),
    ('聽', '听'),
    ('肅', '肃'),
    ('脈', '脉'),
    ('脫', '脱'),
    ('腳', '脚'),
    ('膚', '肤'),
    ('膠', '胶'),
    ('膩', '腻'),
    ('臉', '脸'),
    ('臨', '临'),
    ('臺', '台'),
    ('與', '与'),
    ('興', '兴'),
    ('舉', '举'),
    ('舊', '旧'),
    ('艙', '舱'),
    ('艦', '舰'),
    ('艷', '艳'),
    ('莊', '庄'),
    ('華', '华'),
    ('萊', '莱'),
    ('萬', '万'),
    ('葉', '叶'),
    ('葦', '苇'),
    ('蒼', '苍'),
    ('蓋', '盖'),
    ('蔣', '蒋'),
    ('蔥', '葱'),
    ('薔', '蔷'),
    ('薦', '荐'),
    ('薩', '萨'),
    ('藍', '蓝'),
    ('藝', '艺'),
    ('藥', '药'),
    ('蘇', '苏'),
    ('蘋', '苹'),
    ('蘭', '兰'),
    ('蘿', '萝'),
    ('處', '处'),
    ('虛', '虚'),
    ('號', '号'),
    ('蝕', '蚀'),
    ('蝦', '虾'),
    ('螢', '萤'),
    ('蟲', '虫'),
    ('蟻', '蚁'),
    ('蠅', '蝇'),
    ('術', '术'),
    ('衛', '卫'),
    ('衝', '冲'),
    ('補', '补'),
    ('裝', '装'),
    ('裡', '里'),
    ('製', '制'),
    ('複', '复'),
    ('褲', '裤'),
    ('襪', '袜'),
    ('襯', '衬'),
    ('襲', '袭'),
    ('見', '见'),
    ('規', '规'),
    ('視', '视'),
    ('親', '亲'),
    ('覺', '觉'),
    ('覽', '览'),
    ('觀', '观'),
    ('觸', '触'),
    ('訂', '订'),
    ('計', '计'),
    ('訊', '讯'),
    ('討', '讨'),
    ('訓', '训'),
    ('託', '托'),
    ('記', '记'),
    ('設', '设'),
    ('許', '许'),
    ('訴', '诉'),
    ('診', '诊'),
    ('註', '注'),
    ('証', '证'),
    ('評', '评'),
    ('詞', '词'),
    ('詢', '询'),
    ('試', '试'),
    ('詩', '诗'),
    ('話', '话'),
    ('該', '该'),
    ('詳', '详'),
    ('誇', '夸'),
    ('誌', '志'),
    ('認', '认'),
    ('誕', '诞'),
    ('誘', '诱'),
    ('語', '语'),
    ('誠', '诚'),
    ('誤', '误'),
    ('說', '说'),
    ('誰', '谁'),
    ('課', '课'),
    ('調', '调'),
    ('談', '谈'),
    ('請', '请'),
    ('論', '论'),
    ('諦', '谛'),
    ('謎', '谜'),
    ('謝', '谢'),
    ('謹', '谨'),
    ('證', '证'),
    ('識', '识'),
    ('譜', '谱'),
    ('譯', '译'),
    ('議', '议'),
    ('護', '护'),
    ('譽', '誉'),
    ('讀', '读'),
    ('變', '变'),
    ('讓', '让'),
    ('讚', '赞'),
    ('豐', '丰'),
    ('貓', '猫'),
    ('貝', '贝'),
    ('貞', '贞'),
    ('負', '负'),
    ('財', '财'),
    ('貢', '贡'),
    ('貧', '贫'),
    ('貨', '货'),
    ('販', '贩'),
    ('貪', '贪'),
    ('貫', '贯'),
    ('責', '责'),
    ('貴', '贵'),
    ('買', '买'),
    ('貸', '贷'),
    ('費', '费'),
    ('貼', '贴'),
    ('賀', '贺'),
    ('資', '资'),
    ('賈', '贾'),
    ('賊', '贼'),
    ('賓', '宾'),
    ('賜', '赐'),
    ('賞', '赏'),
    ('賢', '贤'),
    ('賣', '卖'),
    ('質', '质'),
    ('賭', '赌'),
    ('賴', '赖'),
    ('賺', '赚'),
    ('賽', '赛'),
    ('贈', '赠'),
    ('贊', '赞'),
    ('贏', '赢'),
    ('趕', '赶'),
    ('趙', '赵'),
    ('趨', '趋'),
    ('躍', '跃'),
    ('車', '车'),
    ('軌', '轨'),
    ('軍', '军'),
    ('軒', '轩'),
    ('軟', '软'),
    ('軸', '轴'),
    ('較', '较'),
    ('載', '载'),
    ('輔', '辅'),
    ('輕', '轻'),
    ('輝', '辉'),
    ('輩', '辈'),
    ('輪', '轮'),
    ('輯', '辑'),
    ('輸', '输'),
    ('轉', '转'),
    ('轟', '轰'),
    ('辦', '办'),
    ('辭', '辞'),
    ('辯', '辩'),
    ('農', '农'),
    ('這', '这'),
    ('連', '连'),
    ('進', '进'),
    ('遊', '游'),
    ('運', '运'),
    ('過', '过'),
    ('達', '达'),
    ('違', '违'),
    ('遙', '遥'),
    ('遜', '逊'),
    ('遠', '远'),
    ('適', '适'),
    ('遲', '迟'),
    ('遷', '迁'),
    ('選', '选'),
    ('遺', '遗'),
    ('還', '还'),
    ('邊', '边'),
    ('邏', '逻'),
    ('郵', '邮'),
    ('鄉', '乡'),
    ('醜', '丑'),
    ('醫', '医'),
    ('醬', '酱'),
    ('釀', '酿'),
    ('釋', '释'),
    ('針', '针'),
    ('釣', '钓'),
    ('鈴', '铃'),
    ('銀', '银'),
    ('銅', '铜'),
    ('銘', '铭'),
    ('銳', '锐'),
    ('鋼', '钢'),
    ('錄', '录'),
    ('錐', '锥'),
    ('錦', '锦'),
    ('錫', '锡'),
    ('錯', '错'),
    ('鍋', '锅'),
    ('鍵', '键'),
    ('鍾', '钟'),
    ('鎖', '锁'),
    ('鎮', '镇'),
    ('鏡', '镜'),
    ('鐘', '钟'),
    ('鐵', '铁'),
    ('鑑', '鉴'),
    ('鑒', '鉴'),
    ('鑽', '钻'),
    ('長', '长'),
    ('門', '门'),
    ('閃', '闪'),
    ('閉', '闭'),
    ('開', '开'),
    ('閒', '闲'),
    ('間', '间'),
    ('閣', '阁'),
    ('閥', '阀'),
    ('閨', '闺'),
    ('閩', '闽'),
    ('閱', '阅'),
    ('閻', '阎'),
    ('闊', '阔'),
    ('關', '关'),
    ('陣', '阵'),
    ('陰', '阴'),
    ('陳', '陈'),
    ('陸', '陆'),
    ('陽', '阳'),
    ('隊', '队'),
    ('階', '阶'),
    ('際', '际'),
    ('隨', '随'),
    ('險', '险'),
    ('隱', '隐'),
    ('隻', '只'),
    ('雙', '双'),
    ('雜', '杂'),
    ('雞', '鸡'),
    ('離', '离'),
    ('難', '难'),
    ('雲', '云'),
    ('電', '电'),
    ('靈', '灵'),
    ('韓', '韩'),
    ('韻', '韵'),
    ('響', '响'),
    ('頁', '页'),
    ('頂', '顶'),
    ('項', '项'),
    ('順', '顺'),
    ('須', '须'),
    ('預', '预'),
    ('頑', '顽'),
    ('頓', '顿'),
    ('領', '领'),
    ('頭', '头'),
    ('頻', '频'),
    ('顆', '颗'),
    ('題', '题'),
    ('額', '额'),
    ('顏', '颜'),
    ('願', '愿'),
    ('類', '类'),
    ('顧', '顾'),
    ('顯', '显'),
    ('風', '风'),
    ('飄', '飘'),
    ('飛', '飞'),
    ('飯', '饭'),
    ('飲', '饮'),
    ('飽', '饱'),
    ('飾', '饰'),
    ('餅', '饼'),
    ('養', '养'),
    ('餘', '余'),
    ('館', '馆'),
    ('馬', '马'),
    ('駐', '驻'),
    ('駕', '驾'),
    ('駛', '驶'),
    ('駝', '驼'),
    ('駭', '骇'),
    ('駿', '骏'),
    ('騎', '骑'),
    ('騙', '骗'),
    ('騰', '腾'),
    ('騷', '骚'),
    ('驅', '驱'),
    ('驗', '验'),
    ('驚', '惊'),
    ('體', '体'),
    ('髮', '发'),
    ('鬆', '松'),
    ('鬍', '胡'),
    ('鬥', '斗'),
    ('鬧', '闹'),
    ('鬱', '郁'),
    ('魚', '鱼'),
    ('魯', '鲁'),
    ('鮮', '鲜'),
    ('鯉', '鲤'),
    ('鯨', '鲸'),
    ('鳥', '鸟'),
    ('鳳', '凤'),
    ('鳴', '鸣'),
    ('鴉', '鸦'),
    ('鴨', '鸭'),
    ('鴻', '鸿'),
    ('鵝', '鹅'),
    ('鵬', '鹏'),
    ('鶴', '鹤'),
    ('鷹', '鹰'),
    ('麗', '丽'),
    ('麥', '麦'),
    ('麵', '面'),
    ('黃', '黄'),
    ('點', '点'),
    ('黨', '党'),
    ('齊', '齐'),
    ('齋', '斋'),
    ('齒', '齿'),
    ('齡', '龄'),
    ('龍', '龙'),
    ('龐', '庞'),
    ('龜', '龟'),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trad_to_simp_table_is_strictly_sorted() {
        for pair in TRAD_TO_SIMP.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "TRAD_TO_SIMP out of order or duplicate: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn normalizes_separators_fullwidth_and_trad_simp() {
        assert_eq!(normalize_for_match("星奈（蔚藍檔案）"), "星奈(蔚蓝档案)");
        assert_eq!(normalize_for_match("Blue_Archive"), "blue archive");
        assert_eq!(normalize_for_match("eh:parody:blue-archive"), "eh:parody:blue archive");
        assert_eq!(normalize_for_match("黑絲 雙馬尾"), "黑丝 双马尾");
    }

    #[test]
    fn scores_exact_prefix_substring_subsequence_and_typo() {
        let exact = score_match("蔚藍檔案", "蔚蓝档案").unwrap();
        assert_eq!(exact.kind, MatchKind::Exact);

        let prefix = score_match("阿比", "阿比盖尔").unwrap();
        assert_eq!(prefix.kind, MatchKind::Prefix);

        let sub = score_match("档案", "星奈 (蔚藍檔案)").unwrap();
        assert_eq!(sub.kind, MatchKind::Substring);

        let seq_en = score_match("hmiku", "hatsune_miku").unwrap();
        assert_eq!(seq_en.kind, MatchKind::Subsequence);

        let seq_zh = score_match("蔚档", "蔚藍檔案").unwrap();
        assert_eq!(seq_zh.kind, MatchKind::Subsequence);

        let typo_swap = score_match("mkiu", "hatsune_miku").unwrap();
        assert_eq!(typo_swap.kind, MatchKind::Typo);

        let typo_long = score_match("hatsune_mkui", "hatsune_miku").unwrap();
        assert_eq!(typo_long.kind, MatchKind::Typo);

        let typo_voc = score_match("voclaoid", "vocaloid").unwrap();
        assert_eq!(typo_voc.kind, MatchKind::Typo);

        assert!(exact > prefix && prefix > sub && sub > seq_en && seq_en > typo_swap);
        assert!(score_match("zzzxyz", "hatsune_miku").is_none());
    }

    #[test]
    fn dictionary_store_search_supports_trad_simp_subsequence_and_typos() {
        let tmp = tempfile::tempdir().unwrap();
        let dict_dir = tmp.path().join("dict");
        let user_db = tmp.path().join("user.sqlite");
        let store = crate::DictionaryStore::open(&dict_dir, &user_db).unwrap();
        let jsonl_path = tmp.path().join("tags.jsonl");
        std::fs::write(
            &jsonl_path,
            concat!(
                r#"{"raw_tag":"blue_archive","canonical_tag":"blue_archive","category":"copyright","post_count":120000,"aliases":["ba"],"display_name":"蔚蓝档案","locale":"zh_CN"}"#,
                "\n",
                r#"{"raw_tag":"hatsune_miku","canonical_tag":"hatsune_miku","category":"character","post_count":350000,"aliases":["miku"],"display_name":"初音未来","locale":"zh_CN"}"#,
                "\n",
                r#"{"raw_tag":"abigail_williams_(fate)","canonical_tag":"abigail_williams_(fate)","category":"character","post_count":45000,"aliases":["abigail"],"display_name":"阿比盖尔","locale":"zh_CN"}"#,
                "\n",
                r#"{"raw_tag":"vocaloid","canonical_tag":"vocaloid","category":"copyright","post_count":500000,"display_name":"VOCALOID","locale":"zh_CN"}"#,
                "\n"
            ),
        )
        .unwrap();
        store
            .import_file(
                "danbooru",
                crate::models::ImportFormat::JsonlPatch,
                &jsonl_path,
                &crate::importer::ImportOptions::default(),
            )
            .unwrap();

        // 1. Traditional Chinese matches Simplified Chinese translation
        let res = store.search("danbooru", None, "蔚藍檔案", "zh_CN", 10).unwrap();
        assert_eq!(res.first().map(|c| c.canonical_tag.as_str()), Some("blue_archive"));

        // 2. Partial CJK substring ("阿比") matches "阿比盖尔"
        let res = store.search("danbooru", None, "阿比", "zh_CN", 10).unwrap();
        assert_eq!(
            res.first().map(|c| c.canonical_tag.as_str()),
            Some("abigail_williams_(fate)")
        );

        // 3. Fuzzy subsequence ("hmiku", "蔚档")
        let res = store.search("danbooru", None, "hmiku", "zh_CN", 10).unwrap();
        assert_eq!(res.first().map(|c| c.canonical_tag.as_str()), Some("hatsune_miku"));
        let res = store.search("danbooru", None, "蔚档", "zh_CN", 10).unwrap();
        assert_eq!(res.first().map(|c| c.canonical_tag.as_str()), Some("blue_archive"));

        // 4. Typo transposition ("voclaoid", "hatsune_mkiu")
        let res = store.search("danbooru", None, "voclaoid", "zh_CN", 10).unwrap();
        assert_eq!(res.first().map(|c| c.canonical_tag.as_str()), Some("vocaloid"));
        let res = store.search("danbooru", None, "hatsune_mkiu", "zh_CN", 10).unwrap();
        assert_eq!(res.first().map(|c| c.canonical_tag.as_str()), Some("hatsune_miku"));
    }
}
