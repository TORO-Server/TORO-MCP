//! 荒らし対策 (crime-buster のコネクタ) と Discord のツール。Admin 以上の人の頼みを取り次ぐ
//!
//! コネクタ (crime-buster) には、共有の秘密を使わず、**呼び出した利用者の Bearer トークンをそのまま渡す** (OAuth 2.0)。
//! コネクタが auth の `/introspect` に尋ね、いまの Discord のロールが Admin 以上かを、自分で確かめる (ここの判断は、見せるかどうかだけ)。
//! コネクタの audit.jsonl には、トークンの持ち主が残る。Discord のトークンは、このサービスには無い
//! (crime-buster が DiscordSRV の設定から読み、Discord-MCP に渡す)。

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use super::{Caller, UNTRUSTED, arg, failure, success};
use crate::App;
use crate::util::encode_uri_component;

/// 管理用のツールの名前 (定義は assets/mcp/tools_admin.json)
pub const TOOLS: [&str; 17] = [
    "server_container_log_issues",
    "crime_buster_status",
    "crime_buster_list_incidents",
    "crime_buster_get_incident",
    "crime_buster_get_image",
    "crime_buster_report_incident",
    "crime_buster_rollback",
    "crime_buster_dismiss_incident",
    "crime_buster_player_activity",
    "crime_buster_recent_chat",
    "crime_buster_mute_player",
    "crime_buster_kick_player",
    "crime_buster_map_screenshot",
    "crime_buster_get_screenshot",
    "crime_buster_execute_command",
    "discord_search_tools",
    "discord_call_tool",
];

pub fn is_admin_tool(name: &str) -> bool {
    TOOLS.contains(&name)
}

/// コネクタの応答の待ち時間。Muse のコネクターの 1 回の呼び出しは 45 秒で切れるので、それより短くする
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

enum Reply {
    Json(Value),
    Png(Vec<u8>),
}

/// ログ集計コンポーネント (TORO-LogReader) に 1 回頼む。利用者のトークンは渡さず、
/// コンポーネントとの共有秘密だけを付ける (auth の introspect の共有秘密と同じ考え方)
async fn ask_log_reader(app: &App, path_and_query: &str) -> Result<Reply, String> {
    let Some(base) = app.cfg.log_reader_url.as_deref() else {
        return Err("ログ集計コンポーネントが設定されていません".into());
    };
    let mut request = app
        .http
        .request(reqwest::Method::GET, format!("{base}{path_and_query}"))
        .timeout(DEFAULT_TIMEOUT);
    if let Some(secret) = app.cfg.log_reader_key.as_deref() {
        request = request.header("X-Log-Reader-Secret", secret);
    }
    let res = request.send().await.map_err(|e| {
        eprintln!("log-reader: {e}");
        "ログ集計コンポーネントにつなげません".to_string()
    })?;
    let status = res.status();
    let body: Value = res.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(Reply::Json(body));
    }
    let message = body["error"]
        .as_str()
        .unwrap_or("コンポーネントがエラーを返しました");
    Err(format!("{message} (HTTP {})", status.as_u16()))
}

/// 事件の ID として安全か (コネクタの URL にそのまま入れるので、区切りや .. を通さない)
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
}

/// Minecraft のプレイヤー名として安全か
fn valid_player(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// コネクタに 1 回頼む。エラーは、コネクタの `error` をそのまま利用者に見せられる文にして返す
async fn ask(
    app: &App,
    who: &Caller<'_>,
    method: reqwest::Method,
    path_and_query: &str,
    body: Option<Value>,
    timeout: Duration,
) -> Result<Reply, String> {
    let Some(base) = app.cfg.crime_buster_url.as_deref() else {
        return Err("荒らし対策のコネクタが設定されていません".into());
    };
    let mut request = app
        .http
        .request(method, format!("{base}{path_and_query}"))
        .bearer_auth(who.token)
        .timeout(timeout);
    if let Some(body) = body {
        request = request.json(&body);
    }
    // 内部の URL は利用者に見せない。詳しくはログにだけ残す
    let res = request.send().await.map_err(|e| {
        eprintln!("crime-buster: {e}");
        "荒らし対策のコネクタにつなげません".to_string()
    })?;
    let status = res.status();
    let is_png = res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("image/png"));
    if status.is_success() && is_png {
        return res
            .bytes()
            .await
            .map(|b| Reply::Png(b.to_vec()))
            .map_err(|e| {
                eprintln!("crime-buster: {e}");
                "荒らし対策のコネクタから画像を受け取れません".to_string()
            });
    }
    let body: Value = res.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(Reply::Json(body));
    }
    let message = body["error"]
        .as_str()
        .unwrap_or("コネクタがエラーを返しました");
    Err(format!("{message} (HTTP {})", status.as_u16()))
}

fn image_result(png: &[u8], caption: &str) -> Value {
    json!({ "content": [
        { "type": "image", "data": STANDARD.encode(png), "mimeType": "image/png" },
        { "type": "text", "text": caption },
    ] })
}

fn render(reply: Result<Reply, String>, untrusted: bool) -> Value {
    match reply {
        Ok(Reply::Json(body)) if untrusted => success(&format!("{UNTRUSTED}{}", pretty(&body))),
        Ok(Reply::Json(body)) => success(&pretty(&body)),
        Ok(Reply::Png(png)) => image_result(&png, "画像"),
        Err(message) => failure(&message),
    }
}

/// コンソールのコマンドを送れる先 (定義は assets/mcp/tools_admin.json の target の enum)
const CONSOLE_TARGETS: [&str; 2] = ["paper", "velocity"];

/// `/v1/console` の応答を、ツールの結果にする。`ok` が true なら `response` を加工せずそのまま返し、
/// そうでなければコネクタの `error` を失敗として返す
fn console_result(body: &Value) -> Value {
    if body["ok"].as_bool() == Some(true) {
        return match body["response"].as_str() {
            Some(response) => success(response),
            None => failure("コネクタの応答に response がありません"),
        };
    }
    failure(
        body["error"]
            .as_str()
            .unwrap_or("コネクタがエラーを返しました"),
    )
}

fn optional_text(args: &Value, name: &str) -> Option<String> {
    args[name]
        .as_str()
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

fn query(pairs: &[(&str, Option<String>)]) -> String {
    let parts: Vec<String> = pairs
        .iter()
        .filter_map(|(k, v)| {
            v.as_ref()
                .map(|v| format!("{k}={}", encode_uri_component(v)))
        })
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    }
}

/// 数のつもりの引数 (整数でも小数でも、文字列で来ても受ける)。数でなければ None
fn number(args: &Value, name: &str) -> Option<f64> {
    match &args[name] {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub async fn call(app: &App, name: &str, args: &Value, who: &Caller<'_>) -> Value {
    use reqwest::Method;
    let get = |path: String| async move {
        ask(app, who, Method::GET, &path, None, DEFAULT_TIMEOUT).await
    };
    let post = |path: String, body: Value| async move {
        ask(app, who, Method::POST, &path, Some(body), DEFAULT_TIMEOUT).await
    };

    let id = arg(args, "id");
    let player = arg(args, "player");
    let id_ok = valid_id(id);
    let player_ok = valid_player(player);
    let bad_id = || {
        failure("事件の ID が正しくありません (crime_buster_list_incidents の id を使ってください)")
    };
    let bad_player = || failure("プレイヤー名が正しくありません (英数字と _ . で 32 文字まで)");

    match name {
        "server_container_log_issues" => {
            let hours = number(args, "hours").map(|n| (n as i64).to_string());
            let container = optional_text(args, "container");
            let examples = number(args, "examples").map(|n| (n as i64).to_string());
            render(
                ask_log_reader(
                    app,
                    &format!(
                        "/v1/container-log-issues{}",
                        query(&[
                            ("hours", hours),
                            ("container", container),
                            ("examples", examples)
                        ])
                    ),
                )
                .await,
                true,
            )
        }
        "crime_buster_status" => render(get("/v1/status".into()).await, false),
        "crime_buster_list_incidents" => {
            let state = optional_text(args, "state");
            let limit = number(args, "limit").map(|n| (n as i64).to_string());
            render(
                get(format!(
                    "/v1/incidents{}",
                    query(&[("state", state), ("limit", limit)])
                ))
                .await,
                true,
            )
        }
        "crime_buster_get_incident" if id_ok => {
            render(get(format!("/v1/incidents/{id}")).await, true)
        }
        "crime_buster_get_image" if id_ok => {
            let image = arg(args, "name");
            if !valid_id(image) {
                return failure("画像の名前が正しくありません (事件の images にあるもの)");
            }
            match get(format!("/v1/incidents/{id}/images/{image}")).await {
                Ok(Reply::Png(png)) => image_result(&png, &format!("{id} / {image}")),
                Ok(Reply::Json(_)) => failure("画像ではない応答でした"),
                Err(message) => failure(&message),
            }
        }
        "crime_buster_report_incident" if id_ok => render(
            post(
                format!("/v1/incidents/{id}/report"),
                json!({ "note": arg(args, "note") }),
            )
            .await,
            false,
        ),
        "crime_buster_rollback" if id_ok => render(
            post(format!("/v1/incidents/{id}/rollback"), json!({})).await,
            false,
        ),
        "crime_buster_dismiss_incident" if id_ok => render(
            post(
                format!("/v1/incidents/{id}/dismiss"),
                json!({ "reason": arg(args, "reason") }),
            )
            .await,
            false,
        ),
        "crime_buster_player_activity" if player_ok => {
            let hours = number(args, "hours").map(|n| n.to_string());
            render(
                get(format!(
                    "/v1/players/{player}/activity{}",
                    query(&[("hours", hours)])
                ))
                .await,
                true,
            )
        }
        "crime_buster_recent_chat" => {
            let who_filter = optional_text(args, "player");
            if who_filter.as_deref().is_some_and(|p| !valid_player(p)) {
                return bad_player();
            }
            let minutes = number(args, "minutes").map(|n| (n as i64).to_string());
            render(
                get(format!(
                    "/v1/chat{}",
                    query(&[("minutes", minutes), ("player", who_filter)])
                ))
                .await,
                true,
            )
        }
        "crime_buster_mute_player" if player_ok => render(
            post(
                format!("/v1/players/{player}/mute"),
                json!({ "reason": arg(args, "reason") }),
            )
            .await,
            false,
        ),
        "crime_buster_kick_player" if player_ok => render(
            post(
                format!("/v1/players/{player}/kick"),
                json!({ "reason": arg(args, "reason") }),
            )
            .await,
            false,
        ),
        "crime_buster_map_screenshot" => {
            let (Some(x), Some(z)) = (number(args, "x"), number(args, "z")) else {
                return failure("x と z (数) が要ります");
            };
            let mut body = json!({ "x": x, "z": z });
            if let Some(y) = number(args, "y") {
                body["y"] = json!(y);
            }
            if let Some(distance) = number(args, "distance") {
                body["distance"] = json!(distance);
            }
            if let Some(world) = optional_text(args, "world") {
                body["world"] = json!(world);
            }
            // 撮影は 1 分ほどかかる (コネクターの 1 回の呼び出しは 45 秒で切れる) ので、始めるだけにして、job を返す
            render(post("/v1/screenshot".into(), body).await, false)
        }
        "crime_buster_get_screenshot" => {
            let job = arg(args, "job");
            if !valid_id(job) {
                return failure("job が正しくありません (crime_buster_map_screenshot が返した値)");
            }
            match get(format!("/v1/screenshots/{job}")).await {
                Ok(Reply::Png(png)) => image_result(&png, &format!("BlueMap (job {job})")),
                other => render(other, false),
            }
        }
        "crime_buster_execute_command" => {
            let target = arg(args, "target");
            if !CONSOLE_TARGETS.contains(&target) {
                return failure("target が正しくありません (paper か velocity)");
            }
            let command = arg(args, "command");
            if command.is_empty() {
                return failure("command が要ります (先頭の / は付けない)");
            }
            match post(
                "/v1/console".into(),
                json!({ "target": target, "command": command }),
            )
            .await
            {
                Ok(Reply::Json(body)) => console_result(&body),
                Ok(Reply::Png(_)) => failure("コンソールの応答ではない応答でした"),
                Err(message) => failure(&message),
            }
        }
        "discord_search_tools" => {
            let q = optional_text(args, "query");
            render(
                get(format!("/v1/discord/tools{}", query(&[("query", q)]))).await,
                false,
            )
        }
        "discord_call_tool" => {
            let tool = arg(args, "tool");
            if tool.is_empty() {
                return failure("tool が要ります");
            }
            let mut body = json!({ "tool": tool });
            for key in ["pathParams", "queryParams", "body"] {
                if args[key].is_object() {
                    body[key] = args[key].clone();
                }
            }
            for key in ["fields", "reason"] {
                if let Some(text) = optional_text(args, key) {
                    body[key] = json!(text);
                }
            }
            render(post("/v1/discord/call".into(), body).await, true)
        }
        "crime_buster_get_incident"
        | "crime_buster_get_image"
        | "crime_buster_report_incident"
        | "crime_buster_rollback"
        | "crime_buster_dismiss_incident" => bad_id(),
        "crime_buster_player_activity"
        | "crime_buster_mute_player"
        | "crime_buster_kick_player" => bad_player(),
        _ => failure(&format!("不明なツールです: {name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_names_are_checked_before_they_reach_a_url() {
        assert!(valid_id("20261104-101500-testuser"));
        assert!(valid_id("chat-20261104-a.b_c"));
        for bad in [
            "", "../x", "a/b", "a\\b", "a b", "a..b", "a?x=1", "a%2F", "あ",
        ] {
            assert!(!valid_id(bad), "{bad:?}");
        }
        assert!(valid_player("testuser"));
        assert!(valid_player(".Steve_1"));
        for bad in ["", "a b", "a;op", "a\nb", "x".repeat(33).as_str(), "あ"] {
            assert!(!valid_player(bad), "{bad:?}");
        }
    }

    #[test]
    fn query_is_encoded_and_skips_empty_values() {
        assert_eq!(query(&[("a", None), ("b", None)]), "");
        assert_eq!(
            query(&[("player", Some("a b&c".into())), ("limit", None)]),
            "?player=a%20b%26c"
        );
    }

    #[test]
    fn numbers_come_from_numbers_or_strings() {
        let args = json!({ "a": 3, "b": 2.5, "c": " 7 ", "d": "x", "e": true });
        assert_eq!(number(&args, "a"), Some(3.0));
        assert_eq!(number(&args, "b"), Some(2.5));
        assert_eq!(number(&args, "c"), Some(7.0));
        assert_eq!(number(&args, "d"), None);
        assert_eq!(number(&args, "e"), None);
        assert_eq!(number(&args, "missing"), None);
    }
}
