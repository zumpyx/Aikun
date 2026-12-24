use serde_json::json;

use super::*;

fn normalized(schema: Value) -> Value {
    let mut body =
        json!({"tools": [{"type": "function", "function": {"name": "t", "parameters": schema}}]});
    normalize_tools(&mut body);
    body["tools"][0]["function"]["parameters"].clone()
}

fn normalized_functions_spelling(schema: Value) -> Value {
    let mut body = json!({"functions": [{"name": "t", "parameters": schema}]});
    normalize_tools(&mut body);
    body["functions"][0]["parameters"].clone()
}

#[test]
fn tuple_items_become_prefix_items() {
    assert_eq!(
        normalized(json!({"type": "array", "items": [{"type": "string"}, {"type": "number"}]})),
        json!({"type": "array", "prefixItems": [{"type": "string"}, {"type": "number"}], "items": {}})
    );
    // 已是 2020-12 写法:不动
    let modern =
        json!({"type": "array", "prefixItems": [{"type": "string"}], "items": {"type": "number"}});
    assert_eq!(normalized(modern.clone()), modern);
    // items 是单个 schema:不动
    let single = json!({"type": "array", "items": {"type": "string"}});
    assert_eq!(normalized(single.clone()), single);
}

#[test]
fn tuple_items_keep_the_additional_items_tail() {
    assert_eq!(
        normalized(json!({"items": [{"type": "string"}], "additionalItems": false})),
        json!({"prefixItems": [{"type": "string"}], "items": false})
    );
    assert_eq!(
        normalized(
            json!({"items": [{"type": "string"}], "additionalItems": {"type": "number", "minimum": "x"}})
        ),
        json!({"prefixItems": [{"type": "string"}], "items": {"type": "number"}})
    );
}

#[test]
fn empty_tuple_leaves_no_empty_prefix_items() {
    assert_eq!(normalized(json!({"items": []})), json!({"items": {}}));
    assert_eq!(
        normalized(json!({"items": [], "prefixItems": []})),
        json!({"items": {}})
    );
    // 调用方自己给了非空 prefixItems:那是真的位置声明,保留
    assert_eq!(
        normalized(json!({"items": [], "prefixItems": [{"type": "string"}]})),
        json!({"prefixItems": [{"type": "string"}], "items": {}})
    );
}

#[test]
fn caller_supplied_prefix_items_is_the_positional_source() {
    assert_eq!(
        normalized(json!({"items": [{"type": "boolean"}], "prefixItems": [{"type": "string"}]})),
        json!({"prefixItems": [{"type": "string"}], "items": {}})
    );
}

#[test]
fn boolean_exclusive_bounds_become_numeric() {
    assert_eq!(
        normalized(json!({"minimum": 0, "exclusiveMinimum": true})),
        json!({"exclusiveMinimum": 0})
    );
    // 保留原来的数值写法(整数还是整数)
    assert_eq!(
        normalized(json!({"maximum": 10, "exclusiveMaximum": true})),
        json!({"exclusiveMaximum": 10})
    );
    // 没有同级边界可推:删
    assert_eq!(normalized(json!({"exclusiveMinimum": true})), json!({}));
    // false 没有信息量:删
    assert_eq!(
        normalized(json!({"minimum": 0, "exclusiveMinimum": false})),
        json!({"minimum": 0})
    );
    // 已经是数值:不动
    let numeric = json!({"exclusiveMinimum": 5});
    assert_eq!(normalized(numeric.clone()), numeric);
}

#[test]
fn required_becomes_a_deduplicated_string_array() {
    assert_eq!(
        normalized(json!({"required": "name"})),
        json!({"required": ["name"]})
    );
    assert_eq!(normalized(json!({"required": ""})), json!({"required": []}));
    assert_eq!(
        normalized(json!({"required": ["a", "b", "a", 1, "c"]})),
        json!({"required": ["a", "b", "c"]})
    );
    assert_eq!(normalized(json!({"required": 5})), json!({}));
    // 已经合规:原样
    let ok = json!({"required": ["b", "a"]});
    assert_eq!(normalized(ok.clone()), ok);
    let empty = json!({"required": []});
    assert_eq!(normalized(empty.clone()), empty);
}

#[test]
fn external_ref_is_dropped_internal_is_kept() {
    for external in [
        "https://example.com/s.json",
        "//host/s.json#/a",
        "urn:example:s",
    ] {
        assert_eq!(
            normalized(json!({"$ref": external, "description": "doc", "title": "t"})),
            json!({"description": "doc", "title": "t"})
        );
    }
    let internal = json!({"$ref": "#/$defs/x", "$defs": {"x": {"type": "string"}}});
    assert_eq!(normalized(internal.clone()), internal);
}

#[test]
fn wrong_typed_keywords_are_dropped() {
    assert_eq!(
        normalized(json!({
            "title": 1,
            "description": ["x"],
            "pattern": 123,
            "minimum": "0",
            "maxLength": true,
            "uniqueItems": "true",
            "readOnly": 1,
            "allOf": [],
            "anyOf": {},
            "prefixItems": [],
            "required": 3,
            "enum": "x",
            "not": "x",
            "items": "x",
            "additionalProperties": "x"
        })),
        json!({})
    );
    // 类型对的都留着;合法的空数组(required / enum / examples)也留着
    let ok = json!({
        "title": "t",
        "minimum": 0,
        "uniqueItems": true,
        "allOf": [{"type": "string"}],
        "required": [],
        "enum": [],
        "examples": [],
        "not": {"type": "null"},
        "items": true,
        "additionalProperties": false
    });
    assert_eq!(normalized(ok.clone()), ok);
}

#[test]
fn type_keyword_is_repaired() {
    assert_eq!(normalized(json!({"type": "thing"})), json!({}));
    assert_eq!(normalized(json!({"type": 5})), json!({}));
    assert_eq!(normalized(json!({"type": []})), json!({}));
    assert_eq!(
        normalized(json!({"type": ["string", "null"]})),
        json!({"type": ["string", "null"]})
    );
    assert_eq!(
        normalized(json!({"type": ["thing", "string"]})),
        json!({"type": "string"})
    );
    assert_eq!(
        normalized(json!({"type": ["thing", "number", "string"]})),
        json!({"type": ["number", "string"]})
    );
    for t in TYPES {
        assert_eq!(normalized(json!({"type": t})), json!({"type": t}));
    }
}

#[test]
fn pattern_with_surrogate_escape_is_dropped() {
    // 高代理(D800–DBFF)与低代理(DC00–DFFF)都算
    for pattern in [
        "^[^\\uD800-\\uDFFF]*$",
        "^[^\\ud800-\\udfff]*$",
        "^[^\\uDaBf-\\uDFFF]*$",
        "^[^\\uDC00]*$",
        "^[^\\udC1e-\\udFfF]*$",
        "^[^\\uDEAD]*$",
        "^[^\\uDFff]*$",
        "prefix\\uDBFFsuffix",
    ] {
        assert_eq!(
            normalized(json!({"pattern": pattern, "minLength": 1})),
            json!({"minLength": 1}),
            "{pattern}"
        );
    }
    for pattern in [
        "^[^\\uD7FF]*$",
        "^[^\\uD80]*$", // 只有三位:不是 \uXXXX
        "^[^\\uE000]*$",
        "^[^\\u8FFF]*$",
        "\\d+",
        "\\u0000",
        "\\x00",
        "^🚀$",
    ] {
        let schema = json!({"pattern": pattern});
        assert_eq!(normalized(schema.clone()), schema, "{pattern}");
    }
    // 同一写法在别的关键字里被接受
    let kept = json!({"description": "^[^\\uD800-\\uDFFF]*$", "enum": ["\\ud800"]});
    assert_eq!(normalized(kept.clone()), kept);
}

#[test]
fn nested_schemas_are_traversed_and_accepted_shapes_untouched() {
    let schema = json!({
        "type": "object",
        "properties": {
            "a": {"type": "array", "items": {"type": "object", "properties": {"b": {"required": "x"}}, "required": ["q", "q"]}},
            "c": {"allOf": [{"items": [{"type": "string"}]}, {"$ref": "https://e/x"}], "additionalProperties": {"title": 1}},
            "d": {"dependencies": {"p": {"required": "r"}, "q": ["z"]}},
            "e": {"if": {"exclusiveMinimum": true}, "then": {"not": {"type": "object"}}, "else": true},
            "f": true,
            "g": {"oneOf": [{"$defs": {"x": {"items": []}}}, "$defs"]}
        },
        "$defs": {"y": {"patternProperties": {"^a": {"type": "thing"}}}}
    });
    assert_eq!(
        normalized(schema),
        json!({
            "type": "object",
            "properties": {
                "a": {"type": "array", "items": {"type": "object", "properties": {"b": {"required": ["x"]}}, "required": ["q"]}},
                "c": {"allOf": [{"prefixItems": [{"type": "string"}], "items": {}}, {}], "additionalProperties": {}},
                "d": {"dependencies": {"p": {"required": ["r"]}, "q": ["z"]}},
                "e": {"if": {}, "then": {"not": {"type": "object"}}, "else": true},
                "f": true,
                "g": {"oneOf": [{"$defs": {"x": {"items": {}}}}, "$defs"]}
            },
            "$defs": {"y": {"patternProperties": {"^a": {}}}}
        })
    );
}

#[test]
fn a_compliant_schema_is_byte_identical() {
    let schema = json!({
        "type": "object",
        "properties": {
            "command": {"type": "string", "description": "The command"},
            "args": {"type": "array", "items": {"type": "string"}, "minItems": 0},
            "mode": {"type": "string", "enum": ["a", "b"], "default": "a"},
            "cwd": {"anyOf": [{"type": "string"}, {"type": "null"}], "pattern": "^[^\\s]+$"},
            "meta": {"$ref": "#/$defs/meta", "description": "nested"},
            "flags": {"type": "object", "additionalProperties": {"type": "boolean"}, "dependentRequired": {"a": ["b"]}},
            "x-items": {"prefixItems": [{"type": "string"}], "items": false, "uniqueItems": true}
        },
        "required": ["command"],
        "additionalProperties": false,
        "$defs": {"meta": {"type": "object", "properties": {"k": {"type": "integer", "minimum": 0, "exclusiveMaximum": 100}}}}
    });
    let mut body = json!({"tools": [
        {"type": "function", "function": {"name": "run", "description": "Run", "parameters": schema}},
        {"type": "function", "function": {"name": "bare"}}
    ]});
    let before = body.to_string();
    normalize_tools(&mut body);
    assert_eq!(body.to_string(), before);
}

#[test]
fn tools_without_a_schema_or_with_legacy_spelling() {
    assert_eq!(
        normalized_functions_spelling(json!({"required": "x"})),
        json!({"required": ["x"]})
    );
    let mut body = json!({"tools": [{"type": "function", "function": {"name": "t"}}], "functions": [{"name": "u", "parameters": {"type": "thing"}}]});
    normalize_tools(&mut body);
    assert_eq!(body["tools"][0]["function"], json!({"name": "t"}));
    assert_eq!(body["functions"][0]["parameters"], json!({}));
}

#[test]
fn deep_nesting_terminates() {
    let mut schema = json!({"type": "string"});
    for _ in 0..300 {
        schema = json!({"properties": {"x": schema}, "required": "deep"});
    }
    // 上限之外的层不再进,也不溢出
    let out = normalized(schema);
    let mut node = &out;
    let mut levels = 0usize;
    while node.get("required").is_some_and(Value::is_array) {
        levels += 1;
        node = &node["properties"]["x"];
    }
    // 根在第 0 层:第 0..=64 层被归一,第 65 层起原样保留
    assert_eq!(levels, MAX_DEPTH + 1);
    assert_eq!(node["required"], json!("deep"));
}
