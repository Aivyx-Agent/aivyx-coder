//! Rust's tree-sitter grammar, def/ref queries, and language-specific
//! hooks. Moved here unchanged from the crate's old top-level consts —
//! see `docs/superpowers/specs/2026-07-19-repo-map-multi-language-design.md`
//! for why this crate now has one file per language.

pub(crate) const DEF_QUERY: &str = r#"
(function_item name: (identifier) @name) @item
(function_signature_item name: (identifier) @name) @item
(struct_item name: (type_identifier) @name) @item
(enum_item name: (type_identifier) @name) @item
(union_item name: (type_identifier) @name) @item
(trait_item name: (type_identifier) @name) @item
(mod_item name: (identifier) @name) @item
(const_item name: (identifier) @name) @item
(static_item name: (identifier) @name) @item
(type_item name: (type_identifier) @name) @item
(macro_definition name: (identifier) @name) @item
"#;

pub(crate) const REF_QUERY: &str = r#"
(call_expression function: (identifier) @ref)
(call_expression function: (scoped_identifier name: (identifier) @ref))
(call_expression function: (field_expression field: (field_identifier) @ref))
(type_identifier) @ref
(macro_invocation macro: (identifier) @ref)
"#;

pub(crate) fn language() -> tree_sitter::Language {
    tree_sitter::Language::from(tree_sitter_rust::LANGUAGE)
}

pub(crate) fn is_pub(_name: &str, signature: &str) -> bool {
    signature.starts_with("pub ") || signature.starts_with("pub(")
}

/// See `languages::is_common`.
pub(crate) const COMMON: &[&str] = &[
    "Result", "Option", "Some", "None", "Ok", "Err", "String", "Vec", "Box", "Arc", "Rc",
    "Cell", "RefCell", "Mutex", "HashMap", "HashSet", "BTreeMap", "BTreeSet", "Path",
    "PathBuf", "Duration", "Instant", "Ordering", "Error", "Default", "Iterator", "From",
    "Into", "Self", "new", "default", "clone", "unwrap", "expect", "unwrap_or",
    "unwrap_or_else", "unwrap_or_default", "ok", "err", "ok_or", "ok_or_else", "map",
    "map_err", "and_then", "or_else", "filter", "filter_map", "find", "find_map", "any",
    "all", "fold", "collect", "iter", "iter_mut", "into_iter", "next", "chain", "zip",
    "enumerate", "rev", "take", "skip", "last", "first", "count", "len", "is_empty", "push",
    "push_str", "pop", "insert", "remove", "get", "get_mut", "contains", "contains_key",
    "entry", "extend", "clear", "append", "drain", "retain", "sort", "sort_by", "into",
    "from", "to_string", "to_owned", "to_vec", "as_str", "as_bytes", "as_ref", "as_mut",
    "as_deref", "borrow", "deref", "try_from", "try_into", "split", "split_once", "join",
    "trim", "lines", "chars", "bytes", "parse", "replace", "starts_with", "ends_with",
    "strip_prefix", "strip_suffix", "read", "write", "flush", "open", "create", "close",
    "lock", "send", "recv", "spawn", "wait", "poll", "abs", "min", "max", "pow", "eq", "cmp",
    "partial_cmp", "hash", "fmt", "drop", "is_some", "is_none", "is_ok", "is_err", "format",
    "println", "eprintln", "print", "writeln", "assert", "assert_eq", "assert_ne", "panic",
    "vec", "todo", "matches", "debug_assert", "unreachable",
];

/// In (or itself) a `mod tests`: its helpers are of no use to other files.
pub(crate) fn is_test(item: tree_sitter::Node, source: &[u8]) -> bool {
    std::iter::successors(Some(item), |node| node.parent()).any(|node| {
        node.kind() == "mod_item"
            && node
                .child_by_field_name("name")
                .and_then(|name| name.utf8_text(source).ok())
                .is_some_and(|name| name == "test" || name == "tests" || name.ends_with("_tests"))
    })
}
