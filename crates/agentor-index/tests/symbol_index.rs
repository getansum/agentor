use std::{path::Path, sync::Arc};

use agentor_index::{
    FileUpdate, IndexError, RustSymbolCache, SourcePosition, SourceRange, SymbolIndex, SymbolKind,
};

#[test]
fn cache_reuses_equal_content_and_evicts_by_file_and_byte_budgets() {
    for cache in [
        RustSymbolCache::new(1, usize::MAX),
        RustSymbolCache::new(2, 1),
    ] {
        let a = Path::new("a.rs");
        let b = Path::new("b.rs");
        let source = || Ok::<_, IndexError>("fn name() {}".to_owned());
        let first = cache.load(a, source).unwrap();
        let repeated = cache.load(a, source).unwrap();
        let _other = cache.load(b, source).unwrap();
        let after_eviction = cache.load(a, source).unwrap();
        assert_eq!(first.symbols()[0], after_eviction.symbols()[0]);
        assert!(!Arc::ptr_eq(&repeated, &after_eviction));
    }
    let cache = RustSymbolCache::new(1, usize::MAX);
    let path = Path::new("a.rs");
    let first = cache
        .load(path, || Ok::<_, IndexError>("fn old() {}".into()))
        .unwrap();
    let matched = cache
        .load(path, || Ok::<_, IndexError>("fn old() {}".into()))
        .unwrap();
    assert!(Arc::ptr_eq(&first, &matched));
    let new = cache
        .load(path, || Ok::<_, IndexError>("fn new() {}".into()))
        .unwrap();
    assert_eq!(new.symbols()[0].name, "new");
}

#[test]
fn late_read_does_not_replace_concurrently_published_symbols() {
    let cache = RustSymbolCache::new(1, usize::MAX);
    let path = Path::new("a.rs");
    let mut newer = None;
    let older = cache
        .load(path, || {
            newer = Some(cache.load(path, || Ok::<_, IndexError>("fn new() {}".into()))?);
            Ok::<_, IndexError>("fn old() {}".into())
        })
        .unwrap();
    assert_eq!(older.symbols()[0].name, "old");
    let current = cache
        .load(path, || Ok::<_, IndexError>("fn new() {}".into()))
        .unwrap();
    assert!(Arc::ptr_eq(&current, &newer.unwrap()));
}

#[test]
fn replaces_and_removes_only_the_selected_path() {
    let mut index = SymbolIndex::new().unwrap();
    index
        .update_rust("src/z.rs", "fn needle_other() {}")
        .unwrap();
    index
        .update_rust("src/a.rs", "fn needle_old() {} fn needle_also_old() {}")
        .unwrap();
    assert_eq!(
        index
            .search("needle")
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>(),
        ["needle_old", "needle_also_old", "needle_other"]
    );

    assert_eq!(
        index.update_rust("src/a.rs", "fn needle_new() {}").unwrap(),
        FileUpdate {
            symbol_count: 1,
            has_syntax_errors: false,
        }
    );
    assert_eq!(index.search("old").count(), 0);
    assert_eq!(index.search("Needle").count(), 0);
    assert_eq!(index.symbols_in_file("src/a.rs").unwrap().len(), 1);

    assert!(index.remove_file("src/a.rs"));
    assert!(!index.remove_file("src/a.rs"));
    assert!(index.symbols_in_file("src/a.rs").is_none());
    assert_eq!(index.search("").next().unwrap().path, Path::new("src/z.rs"));
}

#[test]
fn reports_utf8_byte_positions_and_half_open_ranges() {
    let mut index = SymbolIndex::new().unwrap();
    let path = Path::new("src/lib.rs");
    let source = "//! intro\r\npub fn café() {} fn r#type() {}";
    index.update_rust(path, source).unwrap();

    let symbol = index.search("café").next().unwrap();
    assert_eq!(symbol.path, path);
    assert_eq!(symbol.kind, SymbolKind::Function);
    assert_eq!(
        symbol.name_range,
        SourceRange {
            start: SourcePosition {
                byte_offset: 18,
                line: 1,
                byte_column: 7,
            },
            end: SourcePosition {
                byte_offset: 23,
                line: 1,
                byte_column: 12,
            },
        }
    );
    let declaration = symbol.declaration_range;
    assert_eq!(
        &source[declaration.start.byte_offset..declaration.end.byte_offset],
        "pub fn café() {}"
    );

    let raw_symbol = index.search("type").next().unwrap();
    assert_eq!(raw_symbol.name, "r#type");
    assert_eq!(raw_symbol.name_range.start.byte_column, 21);
}

#[test]
fn recovers_symbols_from_partial_rust_and_discards_the_previous_snapshot() {
    let mut index = SymbolIndex::new().unwrap();
    let path = "src/partial.rs";
    index.update_rust(path, "fn old() {}").unwrap();

    let source = "fn () {}\nfn incomplete() { let value = ; }\nfn good() {}\nfn unfinished(";
    let update = index.update_rust(path, source).unwrap();
    assert!(update.has_syntax_errors);
    let names: Vec<_> = index
        .search("")
        .map(|symbol| symbol.name.as_str())
        .collect();
    assert_eq!(names, ["incomplete", "good"]);
    assert_eq!(update.symbol_count, names.len());

    let update = index.update_rust(path, "fn (").unwrap();
    assert!(update.has_syntax_errors);
    assert_eq!(update.symbol_count, 0);
    assert_eq!(index.symbols_in_file(path), Some([].as_slice()));
    assert_eq!(index.search("").count(), 0);
}

#[test]
fn classifies_declarations_in_their_syntactic_context() {
    let mut index = SymbolIndex::new().unwrap();
    let update = index
        .update_rust(
            "src/lib.rs",
            r#"
            mod nested {
                enum State { Ready }
                trait Service {
                    type Result;
                    fn run(self: Box<Self>);
                    fn setup();
                }
                impl State {
                    fn replace(&mut self) {
                        fn helper() {}
                    }
                }
                unsafe extern "C" { fn foreign(); }
                macro_rules! example { () => { fn generated() {} } }
            }
            "#,
        )
        .unwrap();
    assert!(!update.has_syntax_errors);
    assert_eq!(
        index
            .search("")
            .map(|symbol| (symbol.name.as_str(), symbol.kind))
            .collect::<Vec<_>>(),
        [
            ("nested", SymbolKind::Module),
            ("State", SymbolKind::Enum),
            ("Ready", SymbolKind::EnumVariant),
            ("Service", SymbolKind::Trait),
            ("Result", SymbolKind::TypeAlias),
            ("run", SymbolKind::Method),
            ("setup", SymbolKind::AssociatedFunction),
            ("replace", SymbolKind::Method),
            ("helper", SymbolKind::Function),
            ("foreign", SymbolKind::Function),
            ("example", SymbolKind::Macro),
        ]
    );
}
