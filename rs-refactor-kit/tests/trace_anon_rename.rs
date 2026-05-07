use quote::ToTokens;
use rs_refactor_kit::imports::{collect_uses, plan_imports};
use rs_refactor_kit::items::extract_bundles;

#[test]
fn anon_rename_use_not_attached_when_unused() {
    // `use base64::Engine as _;` binds the local name `_`. A bundle that calls
    // `.encode()` (a trait method) doesn't reference `_` by name. The kit can't tell
    // that the trait must be in scope for the method call to resolve — so we shouldn't
    // accidentally attach the use either, but we do see it surface in real splits.
    let src = r#"
use base64::Engine as _;
pub struct Foo;
impl Foo {
    pub fn enc(data: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(data).to_string()
    }
}
"#;
    let f = syn::parse_file(src).unwrap();
    let uses = collect_uses(&f);
    let (bundles, _) = extract_bundles(&f, None);
    let plans = plan_imports(&bundles, &uses, &bundles);
    let names: Vec<String> = plans[0]
        .external
        .iter()
        .map(|u| u.to_token_stream().to_string())
        .collect();
    println!("emitted external uses: {names:?}");
    // We *don't* expect to attach `use base64::Engine as _;` since the bundle has no
    // reference to `_`. If this assertion fails, we have a bug in attribution.
    assert!(
        plans[0].external.is_empty(),
        "expected no external uses, got: {names:?}"
    );
}
