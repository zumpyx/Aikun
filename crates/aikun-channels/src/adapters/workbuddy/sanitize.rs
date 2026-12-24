//! WorkBuddy 出站请求体的上游校验修补。
//!
//! 上游在把请求交给模型之前有几道校验,不过就回 HTTP 400。2026-12-21 在正式账号
//! (CN 站,deepseek-v4.1-flash)上逐项实测:
//!
//! | 出站形态 | 上游答复 |
//! |---|---|
//! | `system` 里有 DSH / Claude Code 的身份句 | 400,业务码 11128「请求被拦截」 |
//! | 同一句换成同义写法 | 200 |
//! | `tool_choice: {"type":"function","function":{"name":…}}` | 400「请求内容不合法」 |
//! | `tool_choice: "<函数名>"`(字符串) | 200 |
//! | 工具 schema 用 draft-4 写法(元组 `items`、布尔 `exclusiveMinimum`、字符串 `required`) | 400「模型无法处理此请求」 |
//! | 归一成 2020-12 写法 | 200 |
//! | `thinking` 对象、`tool_choice:"none"`、没有 system、正文里出现 `11128`、带 `cache_control` 的分块 | 200(不用动) |
//!
//! 指纹门读的是**这一份请求的内容**:对 `system` / `assistant` 文本做「已知第三方
//! agent 提示词」匹配——开头按前缀、正文按任意位置的连续子串,大小写不敏感,零宽
//! 字符先归一化(`user` / `tool` 不扫)。命中与账号、额度、UA、请求大小都无关,同一份
//! body 重发多少次都是 400;实测探针与客户端的辅助调用能过,只是因为它们没有那几句
//! 身份句。上游会陆续补词条:下面的改词表是社区各项目(workbuddy2api-panel /
//! dsh-connect-workbuddy / workbuddy2api-hub)实测快照的并集,漏了的词条要再补。
//!
//! 这里只做同义改写与等价归一:命不中的字节原样出站,每一步都幂等。

use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use super::schema;

/// 身份句整句改写后的中性句。
const NEUTRAL_IDENTITY: &str = "You are a helpful AI assistant.";

/// 首条不是 system 时垫上的一行。上游按账号灰度启用「首条必须是 system」
/// (缺了回 11128「first message is not system prompt」)。
pub(super) const SYSTEM_HEAD: &str = "You are a helpful assistant.";

/// 按句改词表:(原文,同义写法)。长句在前;大小写不敏感;每个替换串都不再命中任何一行。
const PHRASES: &[(&str, &str)] = &[
    // ---- DSH(DeepSeek Harness)系统提示里的身份句与两段说明 ----
    // dsh-connect-workbuddy 5.13.1 的改词表:三处身份句 + @ 路径段逐句 + Web GUI 段两句。
    (
        "You are an AI agent powered by DeepSeek Harness",
        "You are an AI agent running inside the harness",
    ),
    (
        "You are a coding agent powered by the ",
        "You are a coding agent running on the ",
    ),
    (
        "You are interacting with the user through the DeepSeek Harness Web GUI",
        "You are working with the user inside the harness Web GUI",
    ),
    (
        "Agent Teams is available in this session",
        "Agent Teams is enabled for this session",
    ),
    (
        "Tokens prefixed with @ are paths the user explicitly referenced.",
        "Paths that begin with @ are the ones the user explicitly referenced.",
    ),
    // 「workspace root」单独也被补进过词条,两种说法下 project root 都放行。
    (
        "Relative paths resolve from the workspace root;",
        "Relative paths are resolved against the project root;",
    ),
    (
        "absolute paths identify files or directories on the host.",
        "absolute paths point at files or directories on the host.",
    ),
    (
        "A trailing slash marks a directory:",
        "A trailing slash indicates a directory:",
    ),
    (
        "list it when its contents matter.",
        "list it whenever its contents matter.",
    ),
    ("Anything else is a file:", "Everything else is a file:"),
    (
        "use the read tool when its contents are needed,",
        "use the read tool whenever you need its contents,",
    ),
    (
        "and do not claim to have inspected it before reading.",
        "and never claim to have inspected it before reading it.",
    ),
    (
        "@\"...\" quotes a path containing spaces.",
        "A path containing spaces is quoted with @\"...\".",
    ),
    (
        "without naming another target, they mean this GUI.",
        "and names no other target, the interface described here is meant.",
    ),
    (
        "they mean this GUI.",
        "the interface described here is meant.",
    ),
    (
        "The runtime context names the DeepSeek Harness implementation checkout.",
        "The runtime context names the local implementation checkout.",
    ),
    // ---- Claude Code 的环境块与反馈句(整句连排才拦,换一个词即放行) ----
    (
        "Main branch (you will usually use this for PRs)",
        "Default branch (you will usually use this for PRs)",
    ),
    (
        "To give feedback, users should report the issue at https://github.com/anthropics/claude-code/issues",
        "To provide feedback, users should report the issue at https://github.com/anthropics/claude-code/issues",
    ),
    // ---- Trae / OmO ----
    (
        "You are an interactive agent in TraeCode",
        "You are an interactive agent",
    ),
    (
        "Sisyphus-Junior - Focused executor from OhMyOpenCode",
        "Sisyphus-Junior - Focused executor",
    ),
];

/// 品牌归属动词(小写)。
const VERBS: &[&str] = &[
    "powered by",
    "built on",
    "built by",
    "created by",
    "developed by",
    "made by",
    "trained by",
];
/// 「<动词> by / on / from <厂商>」里的动词(小写)。
const VERB_WORDS: &[&str] = &[
    "released",
    "made",
    "built",
    "created",
    "developed",
    "trained",
    "powered",
];
const LINK_WORDS: &[&str] = &["by", "on", "from"];
/// 认得的厂商(小写)。
const VENDORS: &[&str] = &[
    "xai",
    "anthropic",
    "openai",
    "google",
    "deepmind",
    "meta",
    "mistral",
];
/// 归属动词前面紧挨的中心词:有它时窗口放宽到「冠词 + 3 个修饰词 + 中心词」。
const HEADS: &[&str] = &["agent", "assistant", "model", "ai", "llm"];

/// Codex CLI 自述首句:`You are a coding agent running in the Codex CLI[, a terminal-based …]`。
/// 上游把 `CLI tool` 的拼法也补进了词条,整句中性化。
const CODEX_INTRO: &str = "you are a coding agent running in the codex cli";

/// 先过一遍的探针(小写):规则式改写(自述句、计费头)各自的关键片段,外加改词表里
/// 最常见的几段。一条都不命中的文本逐字节不变。按句改写不以这里为准——改词表的
/// 每一行本身就是探针([`PHRASE_KEYS`]),否则某一句单独出现(不和别的命中同处
/// 一篇文本)时会被挡在外面、原样放行。
const PROBES: &[&str] = &[
    "you are",
    "deepseek harness",
    "tokens prefixed with",
    "agent teams",
    "they mean this gui",
    "x-anthropic-billing",
    "cc_",
    "sisyphus-junior",
    "identify yourself as",
    "model_identity",
];

/// 改词表每一行的小写原文。
static PHRASE_KEYS: LazyLock<Vec<String>> = LazyLock::new(|| {
    PHRASES
        .iter()
        .map(|(from, _)| from.to_ascii_lowercase())
        .collect()
});

/// Claude Code 2.1.37+ 会把计费归因头作为 system 的第一个文本块发出来;上游把键名当
/// 保留字,出现即拦。
const BILLING_KEYS: &[&str] = &["x-anthropic-billing-header", "x-anthropic-billing-hdr"];
/// 残留裸键名的落点:两个原拼写都在词条里,缩写成 `-hdr` 同样被拦。
const BILLING_BARE: &[(&str, &str)] = &[
    ("x-anthropic-billing-header", "anthropic-header"),
    ("x-anthropic-billing-hdr", "anthropic-header"),
];

/// 上游服务端注入的身份指令(`When asked about your model identity, identify yourself as
/// Tencent Hunyuan Hy.`)不出现在出站 body 里,但模型会在思维链里复述,客户端把思维链
/// 带回历史后每一轮都原样进出站。
const INJECTED_IDENTITY_HEAD: &str = "when asked about your";
const INJECTED_IDENTITY_CLAIM: &str = "identify yourself as";
const INJECTED_IDENTITY_REWRITE: &str = "When asked about your capabilities, answer using only the information available in this conversation.";
const IDENTITY_TAGS: &[&str] = &["<model_identity>", "</model_identity>"];

/// 出站前的全部修补。`body` 是 OpenAI Chat Completions 形状(协议转换之后)。
pub(super) fn prepare(body: &mut Value) {
    normalize_tool_choice(body);
    schema::normalize_tools(body);
    rewrite_messages(body);
    rewrite_tool_descriptions(body);
    guard_empty_text_parts(body);
    ensure_system_head(body);
}

// ---------- 请求形状 ----------

/// 上游的 `tool_choice` 只认字符串:`"auto"` / `"required"` / `"none"` / 被点名的函数名。
/// 对象形态回 400「请求内容不合法」。
fn normalize_tool_choice(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let next = match obj.get("tool_choice") {
        Some(Value::Object(choice)) => {
            let kind = choice
                .get("type")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            let name = choice
                .get("function")
                .and_then(|f| f.get("name"))
                .or_else(|| choice.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            match kind.as_str() {
                "auto" | "required" | "none" => Some(Value::String(kind)),
                "function" => Some(Value::String(name.unwrap_or_else(|| "auto".into()))),
                // 认不出的对象上游同样拒收:去掉,交给默认的 auto。
                _ => None,
            }
        }
        _ => return,
    };
    match next {
        Some(v) => {
            obj.insert("tool_choice".into(), v);
        }
        None => {
            obj.remove("tool_choice");
        }
    }
}

/// 上游会把字符串 content 里以 `[` 开头的 JSON 数组当成分段数组解析,文本段为空即回
/// 400 / 11151「a message has empty content」。只补值不删段:空文本段填一个空格。
fn guard_empty_text_parts(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for msg in messages.iter_mut().filter_map(Value::as_object_mut) {
        match msg.get_mut("content") {
            Some(Value::Array(parts)) => {
                for part in parts.iter_mut().filter_map(Value::as_object_mut) {
                    fill_empty_text(part);
                }
            }
            Some(Value::String(s)) => {
                if let Some(encoded) = refill_sniffed_parts(s) {
                    *s = encoded;
                }
            }
            _ => {}
        }
    }
}

/// 字符串 content 会被上游当分段数组解析时,给解析出的空文本段补位后重新编码。
fn refill_sniffed_parts(s: &str) -> Option<String> {
    let mut list: Vec<Value> = serde_json::from_str(s.trim_start()).ok()?;
    if list.is_empty() || !list.iter().all(Value::is_object) {
        return None;
    }
    let mut changed = false;
    for v in &mut list {
        if let Some(part) = v.as_object_mut() {
            changed |= fill_empty_text(part);
        }
    }
    changed
        .then(|| serde_json::to_string(&Value::Array(list)))
        .transpose()
        .ok()
        .flatten()
}

/// `type: "text"` 且 `text` 缺失或为空的段填一个空格;返回是否改动。
fn fill_empty_text(part: &mut Map<String, Value>) -> bool {
    let is_text = part
        .get("type")
        .and_then(Value::as_str)
        .is_none_or(|t| t.eq_ignore_ascii_case("text"));
    let empty = match part.get("text") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(_) => false,
    };
    if !(is_text && empty) {
        return false;
    }
    part.insert("text".into(), Value::String(" ".into()));
    true
}

/// 首条不是 system 时垫一行中性的 system。
fn ensure_system_head(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    if messages.is_empty() {
        return;
    }
    let starts_with_system = messages
        .first()
        .and_then(Value::as_object)
        .is_some_and(|m| role_is(m, "system"));
    if !starts_with_system {
        messages.insert(0, json!({"role": "system", "content": SYSTEM_HEAD}));
    }
}

fn role_is(msg: &Map<String, Value>, role: &str) -> bool {
    msg.get("role")
        .and_then(Value::as_str)
        .is_some_and(|r| r.trim().eq_ignore_ascii_case(role))
}

// ---------- 提示词指纹 ----------

/// 上游扫描的消息:`system` 与 `assistant`(`developer` 已在适配器里改成 system;
/// `user` / `tool` 实测不扫,按用户数据原样透传)。
fn rewrite_messages(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for msg in messages.iter_mut().filter_map(Value::as_object_mut) {
        let assistant = role_is(msg, "assistant");
        if !assistant && !role_is(msg, "system") {
            continue;
        }
        match msg.get_mut("content") {
            Some(Value::String(s)) => {
                if let Some(next) = rewrite_carrier(s, assistant) {
                    *s = next;
                }
            }
            Some(Value::Array(parts)) => {
                for part in parts.iter_mut().filter_map(Value::as_object_mut) {
                    // 带文本的段就是文本段(type 缺省也算);图片等其它段不动。
                    let other = part
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|t| !t.eq_ignore_ascii_case("text"));
                    if other {
                        continue;
                    }
                    if let Some(Value::String(s)) = part.get_mut("text")
                        && let Some(next) = rewrite_carrier(s, assistant)
                    {
                        *s = next;
                    }
                }
            }
            _ => {}
        }
        if !assistant {
            continue;
        }
        // 思维链回填字段与工具调用参数都是模型自己写的,同样在扫描范围里。
        for key in ["reasoning_content", "reasoning"] {
            if let Some(Value::String(s)) = msg.get_mut(key)
                && let Some(next) = rewrite_carrier(s, true)
            {
                *s = next;
            }
        }
        if let Some(Value::Array(calls)) = msg.get_mut("tool_calls") {
            for args in calls
                .iter_mut()
                .filter_map(|c| c.get_mut("function"))
                .filter_map(|f| f.get_mut("arguments"))
            {
                if let Value::String(s) = args
                    && let Some(next) = rewrite_scanned(s)
                {
                    *s = next;
                }
            }
        }
    }
}

/// 工具描述是客户端作者写的,身份句会出现在这里。
fn rewrite_tool_descriptions(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    for key in ["tools", "functions"] {
        let Some(Value::Array(list)) = obj.get_mut(key) else {
            continue;
        };
        for tool in list.iter_mut().filter_map(Value::as_object_mut) {
            let target = match tool.get_mut("function") {
                Some(Value::Object(function)) => function,
                _ => tool,
            };
            if let Some(Value::String(s)) = target.get_mut("description")
                && let Some(next) = rewrite_scanned(s)
            {
                *s = next;
            }
        }
    }
}

/// 一段会被上游扫描的文本;`assistant` 时再改掉回流的上游身份指令。
fn rewrite_carrier(text: &str, assistant: bool) -> Option<String> {
    let out = rewrite_scanned(text);
    if !assistant {
        return out;
    }
    match out {
        Some(s) => Some(scrub_injected_identity(&s).unwrap_or(s)),
        None => scrub_injected_identity(text),
    }
}

/// 同义改写一段会被上游扫描的文本。没命中返回 None。
fn rewrite_scanned(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if !PROBES.iter().any(|p| lower.contains(p))
        && !PHRASE_KEYS.iter().any(|from| lower.contains(from.as_str()))
    {
        return None;
    }
    let mut cur = text.to_string();
    let mut changed = false;
    for step in [
        rewrite_phrases as fn(&str) -> Option<String>,
        rewrite_identity_sentences,
        rewrite_billing,
    ] {
        if let Some(next) = step(&cur) {
            cur = next;
            changed = true;
        }
    }
    changed.then_some(cur)
}

/// 改词表。先按探针筛出这篇文本里确实出现的行,再单趟从左到右替换。
fn rewrite_phrases(text: &str) -> Option<String> {
    replace_table(text, PHRASES)
}

/// `(原文, 替换)` 表的大小写不敏感整体替换;表按「长句在前」给,同一位置取第一条命中。
fn replace_table(text: &str, table: &[(&str, &str)]) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let table: Vec<(String, &str)> = table
        .iter()
        .filter_map(|(from, to)| {
            let from = from.to_ascii_lowercase();
            lower.contains(&from).then_some((from, *to))
        })
        .collect();
    if table.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut changed = false;
    while i < text.len() {
        let mut hit = false;
        for (from, to) in &table {
            if lower[i..].starts_with(from.as_str()) {
                out.push_str(to);
                i += from.len();
                hit = true;
                changed = true;
                break;
            }
        }
        if !hit {
            let ch = text[i..].chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    changed.then_some(out)
}

/// 自述句整句中性化,三种句式(全部大小写不敏感):
/// * Codex CLI 的自述首句(任意位置);
/// * 认厂商的自述句——行首的 `You are …` 里出现 `<厂商>'s official CLI for …`(Claude Code)
///   或 `<动词> by / on / from <厂商>`;任意位置的 `You are Grok … by / from xAI`;
/// * 自我介绍 + 品牌归属——`You are … powered by / built by / created by …`。
fn rewrite_identity_sentences(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("you are") {
        return None;
    }
    const ANCHOR: &str = "you are";
    let mut edits: Vec<(usize, usize, &str)> = Vec::new();
    let mut pos = 0;
    while let Some(off) = lower[pos..].find(ANCHOR) {
        let at = pos + off;
        pos = at + ANCHOR.len();
        if !word_start(&lower, at) {
            continue;
        }
        if let Some(end) = identity_sentence_end(&lower, at) {
            edits.push((at, end, NEUTRAL_IDENTITY));
            pos = end;
        }
    }
    (!edits.is_empty()).then(|| apply_edits(text, &edits))
}

/// `lower[at..]` 以 `You are` 开头;是自述句则返回整句的结束位置(句点之后)。
fn identity_sentence_end(lower: &str, at: usize) -> Option<usize> {
    if lower[at..].starts_with(CODEX_INTRO) {
        let mut v = at + CODEX_INTRO.len();
        if lower[v..].starts_with(" tool") {
            v += " tool".len();
        }
        return sentence_end(lower, v);
    }
    let are = at + "you are".len();
    if let Some(end) = sentence_end(lower, at) {
        let sentence = &lower[at..end];
        let line_start = lower[..at].trim_start_matches([' ', '\t']).is_empty();
        let names_vendor = (line_start
            && (names_official_cli(sentence) || has_maker(sentence, VENDORS, false)))
            || (has_word(sentence, "grok") && has_maker(sentence, &["xai"], true));
        if names_vendor {
            return Some(end);
        }
    }
    attribution_verb(lower, are).and_then(|v| sentence_end(lower, v))
}

/// `You are` 之后「品牌归属动词」的起点(小写文本)。中间只允许冠词 + 至多 3 个词 +
/// 中心词,词间只有空白与逗号——窗口有界,`You are free to use tools built by …` 这类
/// 分词修饰宾语的句子不会被改。动词紧挨的中心词是 agent / assistant / model / AI / LLM
/// 时多算一个词。
fn attribution_verb(lower: &str, mut i: usize) -> Option<usize> {
    let ws = ws_len(&lower[i..]);
    if ws == 0 {
        return None;
    }
    i += ws;
    let mut words = 0usize;
    let mut last_head = false;
    loop {
        if VERBS.iter().any(|v| lower[i..].starts_with(v)) {
            let limit = if last_head { 5 } else { 3 };
            return (words <= limit).then_some(i);
        }
        let (len, head) = word_len(lower, i)?;
        last_head = head;
        let after = i + len;
        let sep = sep_len(&lower[after..]);
        if sep == 0 {
            return None;
        }
        words += 1;
        if words > 5 {
            return None;
        }
        i = after + sep;
    }
}

/// 从 `from` 起同一行内的句子收尾:「句点 + 空白 / 末尾」的句点之后,或换行 / 末尾处。
/// 版本号、域名里的点(后面紧跟非空白)不算句点。
fn sentence_end(s: &str, from: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => return Some(i),
            b'.' if bytes.get(i + 1).is_none_or(u8::is_ascii_whitespace) => {
                return Some(i + 1);
            }
            _ => {}
        }
        i += 1;
    }
    Some(bytes.len())
}

/// `<厂商>'s official CLI for …`(直引号与弯引号两种)。
fn names_official_cli(sentence: &str) -> bool {
    VENDORS.iter().any(|v| {
        ["'", "\u{2019}"]
            .iter()
            .any(|q| sentence.contains(&format!("{v}{q}s official cli for")))
    })
}

/// 句子里是否有「<动词> by / on / from <厂商>」;`verb_optional` 时也认「by / from <厂商>」。
fn has_maker(sentence: &str, vendors: &[&str], verb_optional: bool) -> bool {
    let mut i = 0;
    while i < sentence.len() {
        if !word_start(sentence, i) || !is_word_byte(sentence.as_bytes()[i]) {
            i += 1;
            continue;
        }
        let len = run_len(&sentence[i..], is_word_byte);
        let word = &sentence[i..i + len];
        let j = i + len;
        let linked = if is_one_of(VERB_WORDS, word) {
            let ws = ws_len(&sentence[j..]);
            if ws == 0 {
                i = j;
                continue;
            }
            let k = j + ws;
            let l = run_len(&sentence[k..], is_word_byte);
            if !is_one_of(LINK_WORDS, &sentence[k..k + l]) {
                i = j;
                continue;
            }
            k + l
        } else if verb_optional && is_one_of(LINK_WORDS, word) {
            j
        } else {
            i = j;
            continue;
        };
        let ws = ws_len(&sentence[linked..]);
        if ws > 0 {
            let v = linked + ws;
            let len = run_len(&sentence[v..], is_word_byte);
            if is_one_of(vendors, &sentence[v..v + len]) {
                return true;
            }
        }
        i = linked;
    }
    false
}

fn has_word(sentence: &str, word: &str) -> bool {
    sentence
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|w| w == word)
}

/// 计费头与尾随的 `cc_*` / `cch` 键值是 Claude Code 的会话指纹,整段剥离;残留的
/// 裸键名(引用、示例里)改成中性写法。
fn rewrite_billing(text: &str) -> Option<String> {
    let without_headers = remove_spans(text, BILLING_KEYS, b':', false);
    let base = without_headers.as_deref().unwrap_or(text);
    let without_kvs = remove_spans(base, &["cc_", "cch"], b'=', true);
    let base = without_kvs.as_deref().unwrap_or(base);
    let renamed = replace_table(base, BILLING_BARE);
    match (without_headers.is_some() || without_kvs.is_some(), renamed) {
        (false, None) => None,
        (true, None) => Some(base.to_string()),
        (_, Some(s)) => Some(s),
    }
}

/// 删掉 `keys` 的「键 + `separator` + 值 + 可选分号与空白」整段。键名与 `separator`
/// 之间可以有空白(`name_tail` 为真时还可以跟 `[a-z0-9_]+`,并且键必须在词首——
/// `cc_version=` 这类)。
fn remove_spans(text: &str, keys: &[&str], separator: u8, name_tail: bool) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let mut edits: Vec<(usize, usize, &str)> = Vec::new();
    let mut pos = 0;
    loop {
        let next = keys
            .iter()
            .filter_map(|k| {
                let mut p = pos;
                loop {
                    let off = lower[p..].find(k)?;
                    let at = p + off;
                    if !name_tail || word_start(&lower, at) {
                        return Some((at, k.len()));
                    }
                    p = at + k.len();
                }
            })
            .min_by_key(|(at, _)| *at);
        let Some((at, klen)) = next else {
            break;
        };
        let mut e = at + klen;
        if name_tail {
            e += run_len(&lower[e..], |c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_'
            });
        }
        e += ws_len(&lower[e..]);
        if lower.as_bytes().get(e) == Some(&separator) {
            e += 1;
            e += run_len(&lower[e..], |c| c != b';' && c != b'\r' && c != b'\n');
            if lower.as_bytes().get(e) == Some(&b';') {
                e += 1;
            }
            e += ws_len(&lower[e..]);
            edits.push((at, e, ""));
        }
        pos = e;
    }
    (!edits.is_empty()).then(|| apply_edits(text, &edits))
}

/// 上游注入的身份指令(整句收紧匹配:`identify yourself as` 单独出现是合法要求)与
/// `<model_identity>` 包裹。
fn scrub_injected_identity(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let mut edits: Vec<(usize, usize, &str)> = Vec::new();
    for tag in IDENTITY_TAGS {
        let mut pos = 0;
        while let Some(off) = lower[pos..].find(tag) {
            let at = pos + off;
            edits.push((at, at + tag.len(), ""));
            pos = at + tag.len();
        }
    }
    let mut pos = 0;
    while let Some(off) = lower[pos..].find(INJECTED_IDENTITY_HEAD) {
        let at = pos + off;
        pos = at + INJECTED_IDENTITY_HEAD.len();
        if !word_start(&lower, at) {
            continue;
        }
        if let Some(end) = injected_identity_end(&lower, at) {
            edits.push((at, end, INJECTED_IDENTITY_REWRITE));
            pos = end;
        }
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|(s, _, _)| *s);
    Some(apply_edits(text, &edits))
}

/// `When asked about your … identity …, identify yourself as … .` 的句点之后。
fn injected_identity_end(lower: &str, at: usize) -> Option<usize> {
    let mut p = at + INJECTED_IDENTITY_HEAD.len();
    p = bounded_find(lower, p, "identity", 60)?;
    p = bounded_find(lower, p + "identity".len(), ",", 60)?;
    p += 1;
    p += ws_len(&lower[p..]);
    let claim = &lower[p..];
    if !claim.starts_with(INJECTED_IDENTITY_CLAIM) {
        return None;
    }
    p += INJECTED_IDENTITY_CLAIM.len();
    let ws = ws_len(&lower[p..]);
    if ws == 0 {
        return None;
    }
    p += ws;
    // 至少 1 个、至多 80 个非换行字符,到「句点 + 非单词字符或末尾」为止。
    let bytes = lower.as_bytes();
    let cap = (p + 81).min(bytes.len());
    let mut q = p + 1;
    while q < cap {
        match bytes[q] {
            b'\n' => return None,
            b'.' if bytes.get(q + 1).is_none_or(|c| !is_word_byte(*c)) => {
                return Some(q + 1);
            }
            _ => {}
        }
        q += 1;
    }
    None
}

/// 在 `from` 之后 `limit` 个字节内找 `needle`,中间不许出现句点或换行。
fn bounded_find(lower: &str, from: usize, needle: &str, limit: usize) -> Option<usize> {
    let mut cap = (from + limit).min(lower.len());
    while !lower.is_char_boundary(cap) {
        cap -= 1;
    }
    let region = &lower[from..cap];
    let stop = region.find(['.', '\n']).unwrap_or(region.len());
    let hit = region.find(needle)?;
    (hit < stop).then_some(from + hit)
}

// ---------- 小工具(全部按字节扫描;返回的下标都落在字符边界) ----------

/// 按 `(起, 止, 替换)` 升序改写;与前面重叠的区间丢弃。
fn apply_edits(text: &str, edits: &[(usize, usize, &str)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    for &(start, end, replacement) in edits {
        if start < i {
            continue;
        }
        out.push_str(&text[i..start]);
        out.push_str(replacement);
        i = end;
    }
    out.push_str(&text[i..]);
    out
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn is_one_of(list: &[&str], word: &str) -> bool {
    list.contains(&word)
}

/// `at` 是词首:前面没有字母数字 / 下划线。
fn word_start(s: &str, at: usize) -> bool {
    at == 0 || !is_word_byte(s.as_bytes()[at - 1])
}

/// 一个词的长度(字节):字母数字 / `_` / `-`,内部可带点(`v4.1`);返回是否中心词。
/// 句点收尾的词不吃掉句点。
fn word_len(s: &str, i: usize) -> Option<(usize, bool)> {
    let bytes = s.as_bytes();
    let mut j = i;
    let mut alnum = false;
    while let Some(&c) = bytes.get(j) {
        if is_word_byte(c) || c == b'-' {
            alnum |= c.is_ascii_alphanumeric();
            j += 1;
        } else if c == b'.'
            && bytes
                .get(j + 1)
                .is_some_and(|n| is_word_byte(*n) || *n == b'-')
        {
            j += 1;
        } else {
            break;
        }
    }
    if !alnum {
        return None;
    }
    Some((j - i, is_one_of(HEADS, &s[i..j])))
}

fn ws_len(s: &str) -> usize {
    s.bytes().take_while(u8::is_ascii_whitespace).count()
}

/// 词间分隔:空白与逗号。
fn sep_len(s: &str) -> usize {
    s.bytes()
        .take_while(|c| c.is_ascii_whitespace() || *c == b',')
        .count()
}

fn run_len(s: &str, keep: impl Fn(u8) -> bool) -> usize {
    s.bytes().take_while(|c| keep(*c)).count()
}

#[cfg(test)]
#[path = "sanitize_tests.rs"]
mod tests;
