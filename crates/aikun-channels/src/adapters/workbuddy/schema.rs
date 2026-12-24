//! WorkBuddy 工具 schema 归一。
//!
//! 上游的 schema 解析器只认 2020-12 的常见写法,draft-4 年代的几种拼法与类型错的
//! 关键字直接回 400「模型无法处理此请求」(业务码 11129 / 11133)。这些拼法多半来自
//! zod 一类的生成器或 MCP 服务器,不是用户手写的。这里按 dingminhua/dsh-connect-workbuddy
//! 的逐项实测(dsh `normalizeToolSchemas`,2026-11-14)做**等价**归一:
//!
//! | 上游拒收的写法 | 归一成 |
//! |---|---|
//! | `items` 是数组(draft-4 元组) | `prefixItems: […]` + `items` 取 `additionalItems`,没有则 `{}` |
//! | `exclusiveMinimum` / `exclusiveMaximum` 是布尔 | 由同级 `minimum` / `maximum` 推出数值;推不出就删 |
//! | `required` 是字符串 / 带重复项 | 去重的字符串数组 |
//! | 外部 `$ref`(`https://…`、`//host/…`) | 删掉引用,对象退化为「任意值」 |
//! | 关键字类型不对(`title: 1`、`minimum: "0"`、`allOf: []`…) | 删掉这个关键字 |
//! | `type` 含未知成员 | 去掉未知成员 |
//! | `pattern` 含 `\uD800`–`\uDFFF` 代理转义 | 删掉 `pattern` |
//!
//! 内部 `$ref`(`#/…`)、`type: ["string","null"]`、`dependencies`、布尔 schema
//! 实测都被接受,原样保留。已经合规的 schema 逐字节不变(保住前缀缓存)。
//! 被删的都是注解或约束,不是结构(`properties` / `required` 列表不动),所以工具
//! 接受的参数集合不变——只是不再被整体拒收。

use serde_json::{Map, Value};

/// 递归上限:真实的 schema 只嵌几层,64 足够,且挡得住恶意文档。
const MAX_DEPTH: usize = 64;

/// 值是「schema 映射」的关键字。
const MAP_KEYS: &[&str] = &[
    "properties",
    "patternProperties",
    "dependentSchemas",
    "$defs",
    "definitions",
];
/// 值是「schema 列表」的关键字。
const LIST_KEYS: &[&str] = &["allOf", "anyOf", "oneOf", "prefixItems"];
/// 值是单个 schema 的关键字。
const SINGLE_KEYS: &[&str] = &[
    "items",
    "additionalItems",
    "additionalProperties",
    "not",
    "contains",
    "if",
    "then",
    "else",
    "propertyNames",
];
/// `dependencies` 的值:数组值是 dependentRequired,对象值是 dependentSchemas。
const DEPENDENCIES_KEY: &str = "dependencies";

const STRING_KEYS: &[&str] = &[
    "title",
    "description",
    "pattern",
    "format",
    "$comment",
    "contentMediaType",
    "contentEncoding",
    "$id",
    "$schema",
    "$anchor",
    "$dynamicAnchor",
    "$dynamicRef",
];
const NUMBER_KEYS: &[&str] = &[
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "minProperties",
    "maxProperties",
    "minContains",
    "maxContains",
];
const BOOL_KEYS: &[&str] = &["uniqueItems", "readOnly", "writeOnly", "deprecated"];
/// 必须是**非空**数组(空数组实测被拒)。
const NON_EMPTY_LIST_KEYS: &[&str] = &["allOf", "anyOf", "oneOf", "prefixItems"];
/// 必须是数组,空数组合法(`required: []` 被接受)。
const STRING_LIST_KEYS: &[&str] = &["required", "enum", "examples"];
const TYPES: &[&str] = &[
    "array", "boolean", "integer", "null", "number", "object", "string",
];

/// 归一 `tools[].function.parameters`(旧拼写 `functions[].parameters` 也认)。
pub(super) fn normalize_tools(body: &mut Value) {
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
            if let Some(params) = target.get_mut("parameters") {
                normalize(params, 0);
            }
        }
    }
}

/// 就地归一一个 schema 节点。布尔 schema 与非对象不动。
fn normalize(node: &mut Value, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    let Value::Object(schema) = node else {
        return;
    };
    // draft-4 转换在前:其中几步要读下面类型修复会删掉的「类型不对」的值。
    normalize_items(schema);
    normalize_exclusive_bound(schema, "exclusiveMinimum", "minimum");
    normalize_exclusive_bound(schema, "exclusiveMaximum", "maximum");
    normalize_required(schema);
    drop_external_ref(schema);
    normalize_meta_types(schema);
    normalize_type(schema);
    drop_surrogate_pattern(schema);

    for key in MAP_KEYS.iter().copied() {
        if let Some(Value::Object(map)) = schema.get_mut(key) {
            for child in map.values_mut() {
                normalize(child, depth + 1);
            }
        }
    }
    for key in LIST_KEYS.iter().copied() {
        if let Some(Value::Array(list)) = schema.get_mut(key) {
            for child in list {
                normalize(child, depth + 1);
            }
        }
    }
    if let Some(Value::Object(map)) = schema.get_mut(DEPENDENCIES_KEY) {
        for child in map.values_mut() {
            normalize(child, depth + 1);
        }
    }
    for key in SINGLE_KEYS.iter().copied() {
        if let Some(child) = schema.get_mut(key) {
            normalize(child, depth + 1);
        }
    }
}

/// draft-4 元组 `items` → `prefixItems` + `items`。调用方自己给了非空 `prefixItems`
/// 时以它为位置来源;空元组不留下空的 `prefixItems`(上游拒收)。
fn normalize_items(schema: &mut Map<String, Value>) {
    let tuple_len = match schema.get("items") {
        Some(Value::Array(tuple)) => tuple.len(),
        _ => return,
    };
    let tail = schema.remove("additionalItems");
    // 刚判断过 `items` 是数组。
    let tuple = schema.remove("items").unwrap_or_default();
    if tuple_len == 0 {
        let caller_has_prefix =
            matches!(schema.get("prefixItems"), Some(Value::Array(p)) if !p.is_empty());
        if !caller_has_prefix {
            schema.remove("prefixItems");
        }
    } else if !schema.contains_key("prefixItems") {
        schema.insert("prefixItems".into(), tuple);
    }
    let tail = match tail {
        Some(keep @ (Value::Bool(_) | Value::Object(_))) => keep,
        _ => Value::Object(Map::new()),
    };
    schema.insert("items".into(), tail);
}

/// draft-4 布尔排他边界 → 数值形态:`{minimum: 0, exclusiveMinimum: true}` 与
/// `{exclusiveMinimum: 0}` 同义。值只能从同级边界推出,推不出就删——`false` 同样
/// 没有信息量(「含边界」本来就是默认),也删。
fn normalize_exclusive_bound(schema: &mut Map<String, Value>, exclusive: &str, bound: &str) {
    let Some(Value::Bool(on)) = schema.get(exclusive) else {
        return;
    };
    if !*on {
        schema.remove(exclusive);
        return;
    }
    match schema.get(bound).filter(|v| v.is_number()).cloned() {
        Some(value) => {
            schema.insert(exclusive.into(), value);
            schema.remove(bound);
        }
        None => {
            schema.remove(exclusive);
        }
    }
}

/// `required` 归一成去重的字符串数组:字符串读作一个属性名,其余非数组没有名字可读、
/// 删掉。已经合规的原样保留。
fn normalize_required(schema: &mut Map<String, Value>) {
    let action = match schema.get("required") {
        None => Action::Keep,
        Some(Value::String(name)) => {
            let names: Vec<Value> = if name.is_empty() {
                Vec::new()
            } else {
                vec![Value::String(name.clone())]
            };
            Action::Set(Value::Array(names))
        }
        Some(Value::Array(list)) => {
            let mut names: Vec<String> = Vec::new();
            for entry in list {
                if let Value::String(s) = entry
                    && !names.iter().any(|n| n == s)
                {
                    names.push(s.clone());
                }
            }
            if names.len() == list.len() {
                Action::Keep
            } else {
                Action::Set(Value::Array(names.into_iter().map(Value::String).collect()))
            }
        }
        Some(_) => Action::Drop,
    };
    apply(schema, "required", action);
}

/// 外部 `$ref` 上游无处解析,删掉引用;兄弟的 `description` 等保留。
fn drop_external_ref(schema: &mut Map<String, Value>) {
    let external = matches!(schema.get("$ref"), Some(Value::String(r)) if !r.is_empty() && !r.starts_with('#'));
    if external {
        schema.remove("$ref");
    }
}

/// 关键字类型不对就删掉这个关键字(`type` 单独修,见 [`normalize_type`])。
fn normalize_meta_types(schema: &mut Map<String, Value>) {
    let mut drop: Vec<&str> = Vec::new();
    for key in STRING_KEYS.iter().copied() {
        if schema.get(key).is_some_and(|v| !v.is_string()) {
            drop.push(key);
        }
    }
    for key in NUMBER_KEYS.iter().copied() {
        if schema.get(key).is_some_and(|v| !v.is_number()) {
            drop.push(key);
        }
    }
    for key in BOOL_KEYS.iter().copied() {
        if schema.get(key).is_some_and(|v| !v.is_boolean()) {
            drop.push(key);
        }
    }
    for key in NON_EMPTY_LIST_KEYS.iter().copied() {
        if !matches!(schema.get(key), Some(Value::Array(a)) if !a.is_empty()) {
            drop.push(key);
        }
    }
    for key in STRING_LIST_KEYS.iter().copied() {
        if schema.get(key).is_some_and(|v| !v.is_array()) {
            drop.push(key);
        }
    }
    for key in SINGLE_KEYS.iter().copied() {
        if schema
            .get(key)
            .is_some_and(|v| !v.is_boolean() && !v.is_object())
        {
            drop.push(key);
        }
    }
    for key in drop {
        schema.remove(key);
    }
}

/// 一个关键字读完之后要做什么。
enum Action {
    Keep,
    Set(Value),
    Drop,
}

fn apply(schema: &mut Map<String, Value>, key: &str, action: Action) {
    match action {
        Action::Keep => {}
        Action::Set(value) => {
            schema.insert(key.into(), value);
        }
        Action::Drop => {
            schema.remove(key);
        }
    }
}

/// `type` 是唯一「修」而不「删」的关键字:去掉未知成员;只剩一个成员就收成字符串;
/// 一个不剩就删(空数组被拒,缺省与它同义)。
fn normalize_type(schema: &mut Map<String, Value>) {
    let action = match schema.get("type") {
        None => Action::Keep,
        Some(Value::String(t)) => {
            if TYPES.contains(&t.as_str()) {
                Action::Keep
            } else {
                Action::Drop
            }
        }
        Some(Value::Array(list)) => {
            let kept: Vec<Value> = list
                .iter()
                .filter_map(Value::as_str)
                .filter(|t| TYPES.contains(t))
                .map(Value::from)
                .collect();
            if list.is_empty() {
                Action::Drop
            } else if kept.len() == list.len() {
                Action::Keep
            } else if kept.is_empty() {
                Action::Drop
            } else if kept.len() == 1 {
                Action::Set(kept.into_iter().next().unwrap_or_default())
            } else {
                Action::Set(Value::Array(kept))
            }
        }
        Some(_) => Action::Drop,
    };
    apply(schema, "type", action);
}

/// `pattern` 里的 `\uD800`–`\uDFFF` 代理转义:上游的 schema 解析器吃不下,删掉这一条
/// 约束(其余关键字里的同一写法被接受,只有 `pattern` 挑)。
fn drop_surrogate_pattern(schema: &mut Map<String, Value>) {
    let surrogate =
        matches!(schema.get("pattern"), Some(Value::String(p)) if has_surrogate_escape(p));
    if surrogate {
        schema.remove("pattern");
    }
}

/// `\u` + 四位十六进制,头两位落在 D800–DFFF(高低代理都算;十六进制大小写都算)。
fn has_surrogate_escape(pattern: &str) -> bool {
    let b = pattern.as_bytes();
    (0..b.len().saturating_sub(5))
        .filter(|&i| b[i] == b'\\' && (b[i + 1] | 0x20) == b'u')
        .any(|i| {
            let hex = &b[i + 2..i + 6];
            // 第二位的 8–F(D80x–DFxx);A–F 大小写都认。
            matches!(hex[0] | 0x20, b'd')
                && hex[1].is_ascii_hexdigit()
                && (hex[1] | 0x20) >= b'8'
                && hex[2..4].iter().all(u8::is_ascii_hexdigit)
        })
}

#[cfg(test)]
#[path = "schema_tests.rs"]
mod tests;
