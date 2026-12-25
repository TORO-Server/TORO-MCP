//! 認可判定の試験ベクタ (`tests/vectors/authz-shared.json`) との照合。
//! ベクタは TORO-Auth の spec/authz (Lean の仕様) が作る。TORO-Auth の docs/authz-spec.md を参照。

use serde_json::Value;
use toro_mcp::identity::Session;

#[test]
fn authz_matches_the_spec() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/vectors/authz-shared.json"
    );
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let admins: Vec<String> = v["admin_roles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap().to_string())
        .collect();
    let cases = v["authz"].as_array().unwrap();
    assert!(cases.len() > 100);
    for case in cases {
        let session = Session {
            claims: case["claims"].as_object().unwrap().clone(),
        };
        let expect = &case["expect"];
        let claims = &case["claims"];
        assert_eq!(
            session.can_write(),
            expect["can_write"].as_bool().unwrap(),
            "can_write {claims}"
        );
        assert_eq!(
            session.is_admin(&admins),
            expect["is_admin"].as_bool().unwrap(),
            "is_admin {claims}"
        );
        assert_eq!(
            session.can_use_admin_tools(&admins),
            expect["can_use_admin_tools"].as_bool().unwrap(),
            "can_use_admin_tools {claims}"
        );
    }
}
