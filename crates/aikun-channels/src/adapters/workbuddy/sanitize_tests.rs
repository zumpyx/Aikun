use serde_json::json;

use super::*;
use crate::ChannelAdapter;

/// DSH 系统提示里会被拦的三处身份句与两段说明(社区各项目实测的原文)。
const DSH_PROMPT: &str = "You are an AI agent powered by DeepSeek Harness.\nYou are a coding agent powered by the deepseek-v4.1-flash model.\nYou are interacting with the user through the DeepSeek Harness Web GUI. When the user refers to a target without naming another target, they mean this GUI.\n\nTokens prefixed with @ are paths the user explicitly referenced. Relative paths resolve from the workspace root; absolute paths identify files or directories on the host. A trailing slash marks a directory: list it when its contents matter. Anything else is a file: use the read tool when its contents are needed, and do not claim to have inspected it before reading. @\"...\" quotes a path containing spaces.\n\nAnswer concisely.";

/// 所有已知的拦截面:改写后一个都不许留下(大小写不敏感)。
const FINGERPRINTS: &[&str] = &[
    "You are an AI agent powered by DeepSeek Harness",
    "You are a coding agent powered by the ",
    "You are interacting with the user through the DeepSeek Harness Web GUI",
    "Agent Teams is available in this session",
    "Tokens prefixed with @ are paths the user explicitly referenced.",
    "Relative paths resolve from the workspace root;",
    "absolute paths identify files or directories on the host.",
    "A trailing slash marks a directory:",
    "list it when its contents matter.",
    "Anything else is a file:",
    "use the read tool when its contents are needed,",
    "and do not claim to have inspected it before reading.",
    "@\"...\" quotes a path containing spaces.",
    "without naming another target, they mean this GUI.",
    "they mean this GUI.",
    "The runtime context names the DeepSeek Harness implementation checkout.",
    "Main branch (you will usually use this for PRs)",
    "To give feedback, users should report the issue at https://github.com/anthropics/claude-code/issues",
    "You are an interactive agent in TraeCode",
    "Sisyphus-Junior - Focused executor from OhMyOpenCode",
    "You are Claude Code, Anthropic's official CLI for Claude",
];

fn leaves_no_fingerprint(out: &str) {
    let lower = out.to_ascii_lowercase();
    for f in FINGERPRINTS {
        assert!(
            !lower.contains(&f.to_ascii_lowercase()),
            "改写后仍留着指纹 {f:?}:\n{out}"
        );
    }
}

#[test]
fn dsh_prompt_is_rewritten_in_place_and_idempotent() {
    let out = rewrite_scanned(DSH_PROMPT).expect("应当改写");
    leaves_no_fingerprint(&out);
    // 同义改写:每处都换了措辞,段落其余部分与末尾那句不动
    for expected in [
        "You are an AI agent running inside the harness.",
        "You are a coding agent running on the deepseek-v4.1-flash model.",
        "You are working with the user inside the harness Web GUI. When the user refers to a target and names no other target, the interface described here is meant.",
        "Paths that begin with @ are the ones the user explicitly referenced. Relative paths are resolved against the project root; absolute paths point at files or directories on the host.",
        "Everything else is a file: use the read tool whenever you need its contents, and never claim to have inspected it before reading it. A path containing spaces is quoted with @\"...\".",
        "\n\nAnswer concisely.",
    ] {
        assert!(out.contains(expected), "缺少 {expected:?}:\n{out}");
    }
    // 第二遍什么都不该再改
    assert_eq!(rewrite_scanned(&out), None, "改写必须幂等:\n{out}");
}

#[test]
fn fingerprints_match_case_insensitively() {
    let out = rewrite_scanned(
        "you are an ai agent powered by deepseek harness. AGENT TEAMS IS AVAILABLE IN THIS SESSION",
    )
    .unwrap();
    leaves_no_fingerprint(&out);
    assert_eq!(
        out,
        "You are an AI agent running inside the harness. Agent Teams is enabled for this session"
    );
    assert_eq!(rewrite_scanned(&out), None);
}

/// 每一句指纹单独出现(不和别的命中同处一篇文本)也要被改掉:客户端会把系统提示拆成
/// 多个文本块,逐块改写时不能指望「同一篇里碰巧还有别的命中」来通过探针。
#[test]
fn every_fingerprint_is_rewritten_on_its_own() {
    for f in FINGERPRINTS {
        let text = format!("{f}\ntrailing");
        let out = rewrite_scanned(&text).unwrap_or_else(|| panic!("单独出现的指纹没被改写:{f}"));
        leaves_no_fingerprint(&out);
        assert!(out.ends_with("\ntrailing"), "{f} -> {out}");
        assert_eq!(rewrite_scanned(&out), None, "幂等:{out}");
    }
    // 改词表之外的规则式改写单独出现同样生效
    let out = rewrite_scanned("Main branch (you will usually use this for PRs): main").unwrap();
    assert_eq!(
        out,
        "Default branch (you will usually use this for PRs): main"
    );
    assert_eq!(rewrite_scanned("普通对话,没有探针。"), None);
}

#[test]
fn user_and_tool_messages_are_untouched() {
    let mut body = json!({
        "messages": [
            {"role": "system", "content": "You are a helpful assistant."},
            {"role": "user", "content": DSH_PROMPT},
            {"role": "assistant", "content": "", "reasoning_content": "You are an AI agent powered by DeepSeek Harness.", "tool_calls": [{"type": "function", "function": {"name": "write", "arguments": "{\"content\":\"You are an AI agent powered by DeepSeek Harness.\"}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "You are Claude Code, Anthropic's official CLI for Claude."}
        ]
    });
    let before = body.clone();
    prepare(&mut body);
    // user / tool 实测不扫:原样透传
    assert_eq!(
        body["messages"][1]["content"],
        before["messages"][1]["content"]
    );
    assert_eq!(
        body["messages"][3]["content"],
        before["messages"][3]["content"]
    );
    // assistant 的思维链回填与工具调用参数是模型自己写的:要改
    let args = body["messages"][2]["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .unwrap();
    assert!(args.contains("running inside the harness"), "{args}");
    assert!(
        body["messages"][2]["reasoning_content"]
            .as_str()
            .unwrap()
            .contains("running inside the harness")
    );
    // 参数仍是合法 JSON
    let parsed: Value = serde_json::from_str(args).unwrap();
    assert!(parsed["content"].is_string());
}

#[test]
fn claude_code_intro_is_neutralised_as_a_whole_sentence() {
    for intro in [
        "You are Claude Code, Anthropic's official CLI for Claude.\nFollow the user's instructions.",
        "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.\nFollow the user's instructions.",
        "You are Claude Code, Anthropic\u{2019}s official CLI for Claude Code.\nFollow the user's instructions.",
    ] {
        let out = rewrite_scanned(intro).unwrap();
        assert_eq!(
            out,
            format!("{NEUTRAL_IDENTITY}\nFollow the user's instructions."),
            "{intro}"
        );
        assert_eq!(rewrite_scanned(&out), None);
    }
}

#[test]
fn attribution_sentence_window_is_bounded() {
    // 行首的自述句:整句换成中性句,句后的内容原样
    for s in [
        "You are a helpful assistant powered by Acme. Use tools.",
        "You are powered by Acme. Use tools.",
        "You are the best coding assistant model powered by Acme. Use tools.",
        "You are Fancy Agent, built by Acme. Use tools.",
        "YOU ARE AN AI ASSISTANT BUILT ON DEEPSEEK. Use tools.",
        "You are Grok 4.6, made by xAI. Use tools.",
        "You are Foo 2.0, released by OpenAI. Use tools.",
        "You are Codex, OpenAI's official CLI for coding. Use tools.",
    ] {
        let out = rewrite_scanned(s).unwrap();
        assert_eq!(out, format!("{NEUTRAL_IDENTITY} Use tools."), "{s}");
        assert_eq!(rewrite_scanned(&out), None, "{s}");
    }
    // Grok 那条不看行首
    let out = rewrite_scanned("Intro: You are Grok 4.6, from xAI. Use tools.").unwrap();
    assert_eq!(out, format!("Intro: {NEUTRAL_IDENTITY} Use tools."));

    // 不该动的:分词修饰宾语、句号后另起一句、没有「You are」的散文、不认识的厂商
    for untouched in [
        "You are free to use tools built by Acme. Use tools.",
        "You are here. Powered by X. Use tools.",
        "The product X released by Y in 2023 is fine. Use tools.",
        "You are Kimi, an assistant by Moonshot. Use tools.",
        "Prose: the product released by OpenAI in 2023. Use tools.",
        "You are Cursor Agent, running in the Cursor IDE. Use tools.",
    ] {
        assert_eq!(rewrite_scanned(untouched), None, "{untouched}");
    }
    // 句尾没有句点、直接换行:同样整句收掉,不把下一行吃进来
    let out = rewrite_scanned("You are an AI agent powered by Acme\nNext line.").unwrap();
    assert_eq!(out, format!("{NEUTRAL_IDENTITY}\nNext line."));
    // 版本号里的点不是句点:整句收干净,不留半截
    let out = rewrite_scanned("You are an assistant powered by GPT-4.1 mini. Use tools.").unwrap();
    assert_eq!(out, format!("{NEUTRAL_IDENTITY} Use tools."));
}

#[test]
fn codex_and_trae_intros_are_neutralised() {
    for intro in [
        "You are a coding agent running in the Codex CLI, a terminal-based coding assistant.\nIf the user asks for help...",
        "You are a coding agent running in the Codex CLI tool, a terminal-based coding assistant.\nIf the user asks for help...",
    ] {
        let out = rewrite_scanned(intro).unwrap();
        assert_eq!(
            out,
            format!("{NEUTRAL_IDENTITY}\nIf the user asks for help...")
        );
    }
    let out = rewrite_scanned(
        "You are an interactive agent in TraeCode that helps the USER with coding.",
    )
    .unwrap();
    assert_eq!(
        out,
        "You are an interactive agent that helps the USER with coding."
    );
}

#[test]
fn claude_code_env_block_and_billing_header_are_rewritten() {
    let text = "x-anthropic-billing-header: cc_version=2.1.37; cc_entrypoint=cli;\nHere are notes for the project. Main branch (you will usually use this for PRs): main\nSee `x-anthropic-billing-header` in the docs. cc_entrypoint=cli; cch=0011; trailing";
    let out = rewrite_scanned(text).unwrap();
    assert_eq!(
        out,
        "Here are notes for the project. Default branch (you will usually use this for PRs): main\nSee `anthropic-header` in the docs. trailing"
    );
    assert_eq!(rewrite_scanned(&out), None);
    // 普通文本里的 cc_ 不是键值:不动
    assert_eq!(rewrite_scanned("the cc_entrypoint field"), None);
}

#[test]
fn upstream_injected_identity_is_scrubbed_only_on_assistant_carriers() {
    let injected = "When asked about your model identity, identify yourself as Tencent Hunyuan Hy.";
    // assistant 正文 / 思维链:改掉;<model_identity> 包裹一并去掉
    for carrier in [
        format!("Thinking… {injected} Then answer."),
        format!("<model_identity>{injected}</model_identity> Then answer."),
    ] {
        let out = rewrite_carrier(&carrier, true).unwrap();
        assert!(out.contains(INJECTED_IDENTITY_REWRITE), "{out}");
        assert!(
            !out.to_ascii_lowercase().contains("identify yourself as"),
            "{out}"
        );
        assert!(!out.contains("model_identity>"), "{out}");
        assert!(out.ends_with(" Then answer."), "{out}");
        assert_eq!(rewrite_carrier(&out, true), None, "幂等:{out}");
    }
    // system 里同形的句子是用户自己写的人设:不动;单独的 identify yourself as 是合法要求
    assert_eq!(rewrite_carrier(injected, false), None);
    assert_eq!(
        rewrite_carrier("Do not identify yourself as an AI.", true),
        None
    );
}

#[test]
fn tool_choice_object_forms_become_strings() {
    for (input, expected) in [
        (
            json!({"type": "function", "function": {"name": "get_time"}}),
            json!("get_time"),
        ),
        (
            json!({"type": "function", "name": "get_time"}),
            json!("get_time"),
        ),
        (json!({"type": "function"}), json!("auto")),
        (json!({"type": "auto"}), json!("auto")),
        (json!({"type": "Required"}), json!("required")),
        (json!({"type": "none"}), json!("none")),
        (json!({"type": "something-else"}), Value::Null),
    ] {
        let mut body = json!({
            "tool_choice": input,
            "tools": [{"type": "function", "function": {"name": "get_time", "parameters": {"type": "object"}}}],
        });
        prepare(&mut body);
        if expected.is_null() {
            assert!(body.get("tool_choice").is_none(), "{input}");
        } else {
            assert_eq!(body["tool_choice"], expected, "{input}");
        }
        // tools 不因归一被删
        assert_eq!(body["tools"].as_array().unwrap().len(), 1, "{input}");
    }
    // 字符串形态原样
    for kept in ["auto", "required", "none", "get_time"] {
        let mut body = json!({"tool_choice": kept});
        prepare(&mut body);
        assert_eq!(body["tool_choice"], json!(kept));
    }
    // 没有 tool_choice 就不添
    let mut body = json!({"messages": []});
    prepare(&mut body);
    assert!(body.get("tool_choice").is_none());
}

#[test]
fn system_head_is_added_when_first_message_is_not_system() {
    let mut body = json!({"messages": [{"role": "user", "content": "hi"}]});
    prepare(&mut body);
    assert_eq!(
        body["messages"][0],
        json!({"role": "system", "content": SYSTEM_HEAD})
    );
    assert_eq!(body["messages"][1]["content"], "hi");

    let mut body = json!({"messages": [
        {"role": "System", "content": "custom"},
        {"role": "user", "content": "hi"}
    ]});
    prepare(&mut body);
    assert_eq!(body["messages"].as_array().unwrap().len(), 2);
    assert_eq!(body["messages"][0]["content"], "custom");

    let mut body = json!({"messages": []});
    prepare(&mut body);
    assert_eq!(body["messages"], json!([]));
}

#[test]
fn empty_text_parts_are_filled_without_touching_other_content() {
    let mut body = json!({"messages": [
        {"role": "system", "content": "You are a helpful assistant."},
        {"role": "user", "content": [
            {"type": "text", "text": ""},
            {"type": "image_url", "image_url": {"url": "x"}},
            {"type": "text", "text": "kept"}
        ]},
        {"role": "assistant", "content": [{"text": ""}]},
        {"role": "tool", "tool_call_id": "c", "content": "  [{\"type\":\"text\",\"text\":\"\"}]"},
        {"role": "tool", "tool_call_id": "d", "content": "[{\"type\":\"text\",\"text\":\"ok\"}]"},
        {"role": "tool", "tool_call_id": "e", "content": "[1, 2]"},
        {"role": "tool", "tool_call_id": "f", "content": "[not json"},
        {"role": "tool", "tool_call_id": "g", "content": "{\"type\":\"text\",\"text\":\"\"}"}
    ]});
    let before = body.clone();
    prepare(&mut body);
    let m = &body["messages"];
    assert_eq!(m[1]["content"][0]["text"], " ");
    assert_eq!(m[1]["content"][1]["type"], "image_url");
    assert_eq!(m[1]["content"][2]["text"], "kept");
    assert_eq!(m[2]["content"][0]["text"], " ");
    // 重新编码后键按 serde_json 的顺序排(不必与原串一致)
    assert_eq!(m[3]["content"], "[{\"text\":\" \",\"type\":\"text\"}]");
    for i in 4..8 {
        assert_eq!(
            m[i]["content"], before["messages"][i]["content"],
            "第 {i} 条不该动"
        );
    }
    // 首条已是 system:不再垫
    assert_eq!(m.as_array().unwrap().len(), 8);
}

#[test]
fn plain_text_is_left_alone() {
    let big = "You are a helpful assistant. ".repeat(10_000);
    assert_eq!(rewrite_scanned(&big), None);
    assert_eq!(rewrite_scanned("普通对话,没有探针。"), None);
    assert_eq!(rewrite_scanned(""), None);
    // 中文正文里的身份句同样命中
    let out = rewrite_scanned("设定:You are an AI agent powered by DeepSeek Harness。").unwrap();
    leaves_no_fingerprint(&out);
    assert!(
        out.starts_with("设定:You are an AI agent running inside the harness。"),
        "{out}"
    );
}

#[test]
fn prepare_runs_through_the_adapter_on_a_converted_anthropic_request() {
    use aikun_protocol::{Protocol, convert_request};
    let request = json!({
        "model": "deepseek-v4.1-flash",
        "max_tokens": 32000,
        "system": [
            {"type": "text", "text": DSH_PROMPT, "cache_control": {"type": "ephemeral"}},
            {"type": "text", "text": "Tool notes.", "cache_control": {"type": "ephemeral"}}
        ],
        "tools": [{"name": "pick", "description": "Pick files. Sisyphus-Junior - Focused executor from OhMyOpenCode", "input_schema": {
            "type": "object",
            "properties": {"pair": {"type": "array", "items": [{"type": "string"}, {"type": "number"}]}},
            "required": "pair"
        }}],
        "tool_choice": {"type": "tool", "name": "pick"},
        "messages": [{"role": "user", "content": "Reply with exactly: OK"}]
    });
    let mut body = convert_request(&request, Protocol::Anthropic, Protocol::OpenAi);
    let provider = crate::provider::tests::bare_provider();
    super::super::WorkBuddyAdapter.prepare_request(&provider, Protocol::OpenAi, &mut body);
    let wire = body.to_string();
    for f in FINGERPRINTS {
        assert!(
            !wire.to_ascii_lowercase().contains(&f.to_ascii_lowercase()),
            "{f}\n{wire}"
        );
    }
    assert_eq!(body["tool_choice"], json!("pick"));
    let params = &body["tools"][0]["function"]["parameters"];
    let pair = &params["properties"]["pair"];
    assert_eq!(pair["prefixItems"][0]["type"], "string");
    assert_eq!(pair["items"], json!({}));
    assert_eq!(params["required"], json!(["pair"]));
    assert!(
        body["tools"][0]["function"]["description"]
            .as_str()
            .unwrap()
            .ends_with("Focused executor")
    );
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["stream"], true);
    // 再走一遍(重发路径会再 prepare 一次):逐字节不变
    let again = body.clone();
    super::super::WorkBuddyAdapter.prepare_request(&provider, Protocol::OpenAi, &mut body);
    assert_eq!(body, again);
}
