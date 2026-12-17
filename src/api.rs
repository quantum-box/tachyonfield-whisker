//! Field API と Cognito への呼び出し。
//!
//! どれも同期（ブロッキング）呼び出しなので、UI からは必ず
//! `run_blocking` 経由で別スレッドで呼ぶ。トークンはメモリにだけ持ち、
//! ディスクには書かない。

use std::time::Duration;

use serde_json::{Value, json};

/// Web クライアント（apps/client/src/platform/auth/auth-config.ts）と同じ公開クライアント。
const COGNITO_ENDPOINT: &str = "https://cognito-idp.ap-northeast-1.amazonaws.com/";
const COGNITO_CLIENT_ID: &str = "5n3h0du82ll3t02m99gnr8qj27";

const FIELD_API_BASE_URL: &str = "https://tachyon-field-api.txcloud.app";

/// apps/client/src/tenant/tenant-api.ts の OPERATOR_IDS / PLATFORM_IDS と同じ値。
const ENVIRONMENTS: [(&str, &str, &str); 2] = [
    (
        "production",
        "tn_01j91h09tpj5ehwbwfwfxpak2b",
        "tn_01hjjn348rn3t49zz6hvmfq67p",
    ),
    (
        "sandbox",
        "tn_01hy91qw3362djx6z9jerr34v4",
        "tn_01hjryxysgey07h5jz5wagqj0m",
    ),
];

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Tenant {
    pub id: String,
    pub name: String,
    pub environment: String,
    pub platform_id: String,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .build()
}

/// サインインの結果。リフレッシュトークンは次回起動時の自動サインインに使う。
pub struct Session {
    pub access_token: String,
    pub refresh_token: Option<String>,
}

/// アクセストークンが切れたときに `describe_error` が返す文言。
/// 画面側はこれを見て、リフレッシュトークンで取り直す。
pub const EXPIRED: &str = "サインインの有効期限が切れました。もう一度サインインしてください";

/// Cognito が断ったときの中身。`kind` は `__type`（`CodeMismatchException` など）。
#[derive(Debug)]
enum CognitoFailure {
    Rejected { kind: String, message: Option<String> },
    Transport(String),
}

impl CognitoFailure {
    fn kind(&self) -> &str {
        match self {
            Self::Rejected { kind, .. } => kind,
            Self::Transport(_) => "",
        }
    }

    /// 画面に出す文言。
    fn describe(self) -> String {
        match self {
            Self::Rejected { kind, message } => match kind.as_str() {
                "NotAuthorizedException" => REJECTED.into(),
                "UserNotFoundException" => "このアカウントは見つかりません".into(),
                "UserNotConfirmedException" => "アカウントの確認が終わっていません".into(),
                _ => message.unwrap_or_else(|| "サインインに失敗しました".into()),
            },
            Self::Transport(error) => error,
        }
    }
}

fn cognito_raw(target: &str, body: Value) -> Result<Value, CognitoFailure> {
    let response = agent()
        .post(COGNITO_ENDPOINT)
        .set("Content-Type", "application/x-amz-json-1.1")
        .set(
            "X-Amz-Target",
            &format!("AWSCognitoIdentityProviderService.{target}"),
        )
        .send_string(&body.to_string());
    match response {
        Ok(response) => response
            .into_json()
            .map_err(|e| CognitoFailure::Transport(e.to_string())),
        Err(ureq::Error::Status(_, response)) => {
            let value: Value = response.into_json().unwrap_or(Value::Null);
            Err(CognitoFailure::Rejected {
                kind: value["__type"].as_str().unwrap_or_default().to_owned(),
                message: value["message"].as_str().map(str::to_owned),
            })
        }
        Err(error) => Err(CognitoFailure::Transport(format!("通信できません: {error}"))),
    }
}

fn cognito(target: &str, body: Value) -> Result<Value, String> {
    cognito_raw(target, body).map_err(CognitoFailure::describe)
}

fn session_from(value: Value) -> Result<Session, String> {
    if let Some(challenge) = value["ChallengeName"].as_str() {
        return Err(format!(
            "追加の確認（{challenge}）が必要なアカウントです。この試作アプリはまだ対応していません"
        ));
    }
    let result = &value["AuthenticationResult"];
    let access_token = result["AccessToken"]
        .as_str()
        .map(str::to_owned)
        .ok_or("サインイン結果にトークンがありません")?;
    Ok(Session {
        access_token,
        refresh_token: result["RefreshToken"].as_str().map(str::to_owned),
    })
}

/// パスワードでのサインインの結果。認証アプリの確認コードが要るアカウントでは
/// `NeedsCode` が返るので、`confirm_code` で 6 桁を送って続ける。
pub enum SignIn {
    Done(Session),
    NeedsCode(CodeChallenge),
}

/// 確認コードを送るときに要るもの。Cognito の手続きは約 3 分で切れる。
#[derive(Clone, Debug, PartialEq)]
pub struct CodeChallenge {
    pub session: String,
    pub username: String,
}

/// 確認コードを送って失敗したとき。
#[derive(Debug, PartialEq)]
pub enum CodeError {
    /// コードが違う。同じ画面でもう一度入れてもらう。
    WrongCode,
    /// 手続きが切れた。パスワードの入力からやり直す。
    Expired,
    /// そのほか（通信できない など）。
    Other(String),
}

pub const WRONG_CODE: &str =
    "確認コードが正しくありません。認証アプリに表示されている最新の 6 桁を入力してください。";
pub const CODE_EXPIRED: &str = "サインインの手続きが途中で切れました。もう一度お試しください。";

impl CodeError {
    pub fn message(&self) -> String {
        match self {
            Self::WrongCode => WRONG_CODE.into(),
            Self::Expired => CODE_EXPIRED.into(),
            Self::Other(message) => message.clone(),
        }
    }
}

/// 確認コードが 6 桁の数字としてそろっているか。
pub fn is_complete_code(code: &str) -> bool {
    code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit())
}

/// ID とパスワードで Cognito にサインインする。
pub fn sign_in(username: &str, password: &str) -> Result<SignIn, String> {
    sign_in_with(&cognito_raw, username, password)
}

fn sign_in_with(
    call: &dyn Fn(&str, Value) -> Result<Value, CognitoFailure>,
    username: &str,
    password: &str,
) -> Result<SignIn, String> {
    let value = call(
        "InitiateAuth",
        json!({
            "AuthFlow": "USER_PASSWORD_AUTH",
            "ClientId": COGNITO_CLIENT_ID,
            "AuthParameters": { "USERNAME": username, "PASSWORD": password },
        }),
    )
    .map_err(CognitoFailure::describe)?;
    if value["ChallengeName"].as_str() == Some("SOFTWARE_TOKEN_MFA") {
        let session = value["Session"]
            .as_str()
            .ok_or("確認コードの手続きを始められませんでした")?
            .to_owned();
        let username = value["ChallengeParameters"]["USER_ID_FOR_SRP"]
            .as_str()
            .filter(|name| !name.is_empty())
            .unwrap_or(username)
            .to_owned();
        return Ok(SignIn::NeedsCode(CodeChallenge { session, username }));
    }
    session_from(value).map(SignIn::Done)
}

/// 認証アプリの 6 桁で、途中のサインインを終える。
pub fn confirm_code(challenge: &CodeChallenge, code: &str) -> Result<Session, CodeError> {
    confirm_code_with(&cognito_raw, challenge, code)
}

fn confirm_code_with(
    call: &dyn Fn(&str, Value) -> Result<Value, CognitoFailure>,
    challenge: &CodeChallenge,
    code: &str,
) -> Result<Session, CodeError> {
    let value = call(
        "RespondToAuthChallenge",
        json!({
            "ChallengeName": "SOFTWARE_TOKEN_MFA",
            "ClientId": COGNITO_CLIENT_ID,
            "Session": challenge.session,
            "ChallengeResponses": {
                "USERNAME": challenge.username,
                "SOFTWARE_TOKEN_MFA_CODE": code,
            },
        }),
    )
    .map_err(|failure| match failure.kind() {
        "CodeMismatchException" => CodeError::WrongCode,
        "NotAuthorizedException" | "ExpiredCodeException" => CodeError::Expired,
        _ => CodeError::Other(failure.describe()),
    })?;
    session_from(value).map_err(CodeError::Other)
}

// ------------------------------------------------ Google・パスキーでのサインイン
//
// Cognito のサインイン画面（マネージドログイン）をサインイン用ブラウザで開き、
// 認可コード＋PKCE で受け取る。パスキーはこの画面でしか使えず、Google 連携もここで動く。
// 戻り先 `tachyonfield-whisker://auth/callback` は、アプリクライアント（fieldv2-public-pkce）に
// tachyonfield の PR #4655 で登録する。それがマージされるまでは、本番ではブラウザから戻れない。

const AUTHORIZE_URL: &str = "https://auth-pool.n1.tachy.one/oauth2/authorize";
const TOKEN_URL: &str = "https://auth-pool.n1.tachy.one/oauth2/token";
/// 戻り先。このアプリ専用のもの。
const REDIRECT_URI: &str = "tachyonfield-whisker://auth/callback";
/// サインイン用ブラウザが戻り先として見張るスキーム。
pub const REDIRECT_SCHEME: &str = "tachyonfield-whisker";
const SCOPES: &str = "openid email profile aws.cognito.signin.user.admin";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WebMethod {
    Google,
    Passkey,
}

/// ブラウザで開くサインイン 1 回分。`state` と `verifier` は戻ってくるまで手元に持つ。
#[derive(Clone, Debug)]
pub struct WebSignIn {
    pub url: String,
    pub state: String,
    pub verifier: String,
}

fn random_url_safe(bytes: usize) -> Result<String, String> {
    use base64::Engine;
    let mut buffer = vec![0u8; bytes];
    getrandom::getrandom(&mut buffer).map_err(|_| "サインインを準備できませんでした")?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buffer))
}

fn code_challenge(verifier: &str) -> String {
    use base64::Engine;
    use sha2::Digest;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()))
}

fn web_sign_in_url(method: WebMethod, state: &str, challenge: &str) -> String {
    let mut parameters = vec![
        ("client_id", COGNITO_CLIENT_ID),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("lang", "ja"),
        ("redirect_uri", REDIRECT_URI),
        ("response_type", "code"),
        ("scope", SCOPES),
        ("state", state),
    ];
    match method {
        // Cognito の画面を飛ばして Google へ。複数の Google アカウントから選べるようにする。
        WebMethod::Google => {
            parameters.push(("identity_provider", "Google"));
            parameters.push(("prompt", "select_account"));
        }
        // 前のサインインが残っていても、パスキーを使う画面を必ず出す。
        WebMethod::Passkey => parameters.push(("prompt", "login")),
    }
    let query: Vec<String> = parameters
        .into_iter()
        .map(|(key, value)| format!("{key}={}", encode_query(value)))
        .collect();
    format!("{AUTHORIZE_URL}?{}", query.join("&"))
}

/// Google またはパスキーでのサインインを始める。
pub fn start_web_sign_in(method: WebMethod) -> Result<WebSignIn, String> {
    let verifier = random_url_safe(64)?;
    let state = random_url_safe(32)?;
    Ok(WebSignIn {
        url: web_sign_in_url(method, &state, &code_challenge(&verifier)),
        state,
        verifier,
    })
}

fn decode_query(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            byte => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 戻り先の URL から認可コードを取り出す。`state` が違うもの・断られたものは通さない。
pub fn read_web_callback(callback: &str, expected_state: &str) -> Result<String, String> {
    let rest = callback
        .strip_prefix(REDIRECT_URI)
        .ok_or("サインインの戻り先が違います。もう一度お試しください")?;
    if !rest.is_empty() && !rest.starts_with('?') {
        return Err("サインインの戻り先が違います。もう一度お試しください".into());
    }
    let query = rest.strip_prefix('?').unwrap_or_default();
    let query = query.split('#').next().unwrap_or_default();
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "code" => code = Some(decode_query(value)),
            "state" => state = Some(decode_query(value)),
            "error" => error = Some(decode_query(value)),
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Err("サインインの手続きが途中で切れました。もう一度お試しください。".into());
    }
    if error.is_some() {
        return Err("サインインできませんでした。もう一度お試しください".into());
    }
    code.filter(|code| !code.is_empty())
        .ok_or_else(|| "サインインできませんでした。もう一度お試しください".into())
}

fn session_from_token_response(value: &Value) -> Result<Session, String> {
    let access_token = value["access_token"]
        .as_str()
        .map(str::to_owned)
        .ok_or("サインイン結果にトークンがありません")?;
    Ok(Session {
        access_token,
        refresh_token: value["refresh_token"].as_str().map(str::to_owned),
    })
}

/// 受け取った認可コードを、トークンに換える。
pub fn exchange_web_code(code: &str, verifier: &str) -> Result<Session, String> {
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", COGNITO_CLIENT_ID),
        ("code", code),
        ("redirect_uri", REDIRECT_URI),
        ("code_verifier", verifier),
    ];
    let value: Value = match agent().post(TOKEN_URL).send_form(&form) {
        Ok(response) => response.into_json().map_err(|e| e.to_string())?,
        Err(ureq::Error::Status(_, _)) => {
            return Err("サインインの手続きが途中で切れました。もう一度お試しください。".into());
        }
        Err(error) => return Err(format!("通信できません: {error}")),
    };
    session_from_token_response(&value)
}

/// 保存しておいたリフレッシュトークンで、新しいアクセストークンを取る。
pub fn refresh(refresh_token: &str) -> Result<Session, String> {
    session_from(
        cognito(
            "InitiateAuth",
            json!({
                "AuthFlow": "REFRESH_TOKEN_AUTH",
                "ClientId": COGNITO_CLIENT_ID,
                "AuthParameters": { "REFRESH_TOKEN": refresh_token },
            }),
        )
        .map_err(|error| {
            // 断られた（期限切れ・取り消し済み）ときだけ EXPIRED。通信の失敗はそのまま返す。
            if error == REJECTED {
                EXPIRED.to_owned()
            } else {
                error
            }
        })?,
    )
    .map_err(|_| EXPIRED.to_owned())
}

/// Cognito がトークンやパスワードを受け付けなかったときの文言（`cognito` が返す）。
const REJECTED: &str = "メールアドレスかパスワードが違います";

/// サインアウト時に、リフレッシュトークンを Cognito 側でも使えなくする。
pub fn revoke(refresh_token: &str) {
    let _ = cognito(
        "RevokeToken",
        json!({ "ClientId": COGNITO_CLIENT_ID, "Token": refresh_token }),
    );
}

fn field_request(
    method: &str,
    path: &str,
    token: &str,
    operator_id: &str,
    platform_id: &str,
) -> ureq::Request {
    agent()
        .request(method, &format!("{FIELD_API_BASE_URL}{path}"))
        .set("Authorization", &format!("Bearer {token}"))
        .set("x-operator-id", operator_id)
        .set("x-platform-id", platform_id)
        .set("Accept", "application/json")
}

fn describe_error(error: ureq::Error) -> String {
    match error {
        ureq::Error::Status(401, _) => EXPIRED.into(),
        ureq::Error::Status(403, _) => "この操作の権限がありません".into(),
        ureq::Error::Status(status, response) => {
            let body: Value = response.into_json().unwrap_or(Value::Null);
            let message = body["message"]
                .as_str()
                .or_else(|| body["error"].as_str())
                .unwrap_or("");
            format!("Field API がエラーを返しました（{status}）{message}")
        }
        ureq::Error::Transport(transport) => format!("通信できません: {transport}"),
    }
}

/// 本番・サンドボックスの両方から、使えるテナントを集める。
/// 片方だけ失敗した場合は、取れた方を返す。
pub fn list_tenants(token: &str) -> Result<Vec<Tenant>, String> {
    let mut tenants: Vec<Tenant> = Vec::new();
    let mut last_error = None;

    for (environment, operator_id, platform_id) in ENVIRONMENTS {
        let response = field_request(
            "POST",
            "/get_tenants?required_action=field%3AListTenants",
            token,
            operator_id,
            platform_id,
        )
        .call();
        let items: Vec<Value> = match response {
            Ok(response) => response.into_json().map_err(|e| e.to_string())?,
            Err(error) => {
                last_error = Some(describe_error(error));
                continue;
            }
        };
        for item in items {
            let (Some(id), Some(name)) = (item["id"].as_str(), item["name"].as_str()) else {
                continue;
            };
            if tenants.iter().any(|t| t.id == id) {
                continue;
            }
            tenants.push(Tenant {
                id: id.to_owned(),
                name: name.trim().to_owned(),
                environment: item["environment"]
                    .as_str()
                    .unwrap_or(environment)
                    .to_owned(),
                platform_id: item["platformId"]
                    .as_str()
                    .unwrap_or(platform_id)
                    .to_owned(),
            });
        }
    }

    if tenants.is_empty() {
        if let Some(error) = last_error {
            return Err(error);
        }
    }
    tenants.sort_by(|a, b| {
        (a.environment != "production", &a.name).cmp(&(b.environment != "production", &b.name))
    });
    Ok(tenants)
}

/// 機能の一覧を取る。応答の `list_key`（`items` など）に入った配列を返す。
/// 配列がそのまま返る API にも対応する。
///
/// 応答に `hasMore: true` があれば `offset` を進めて続きも読み、全部をつなげて返す
/// （画面の検索は手元の行で絞り込むので、読み残すと見つからなくなる）。
/// 読みすぎを防ぐため `MAX_PAGES` ページで止める。
pub fn fetch_list(
    token: &str,
    tenant: &Tenant,
    path: &str,
    list_key: &str,
) -> Result<Vec<Value>, String> {
    const MAX_PAGES: usize = 20;
    let mut list = Vec::new();
    for _ in 0..MAX_PAGES {
        let page_path = if list.is_empty() {
            path.to_owned()
        } else {
            let joiner = if path.contains('?') { '&' } else { '?' };
            format!("{path}{joiner}offset={}", list.len())
        };
        let body: Value = field_request("GET", &page_path, token, &tenant.id, &tenant.platform_id)
            .call()
            .map_err(describe_error)?
            .into_json()
            .map_err(|e| format!("応答を読めません: {e}"))?;
        let (items, has_more) = match body {
            Value::Array(items) => (items, false),
            mut body => {
                let has_more = body["hasMore"]
                    .as_bool()
                    .or_else(|| body["has_more"].as_bool());
                match body[list_key].take() {
                    Value::Array(items) => (items, has_more.unwrap_or(false)),
                    _ => return Err("応答の形が想定と違います".into()),
                }
            }
        };
        let got = items.len();
        list.extend(items);
        if !has_more || got == 0 {
            break;
        }
    }
    Ok(list)
}

/// 案件のパイプラインと段階は ID（`pl_…` / `ps_…`）で届くので、名前に置き換える。
/// パイプラインの定義が読めないときや、見つからない ID は画面に出さない（ID は見せない）。
pub fn resolve_pipelines(token: &str, tenant: &Tenant, deals: &mut [Value]) {
    let mut names = std::collections::HashMap::new();
    if let Ok(body) = field_request(
        "GET",
        "/v1/erp/pipelines",
        token,
        &tenant.id,
        &tenant.platform_id,
    )
    .call()
    .map_err(describe_error)
    .and_then(|r| r.into_json::<Value>().map_err(|e| e.to_string()))
    {
        for pipeline in body["items"].as_array().into_iter().flatten() {
            if let (Some(id), Some(label)) = (pipeline["id"].as_str(), pipeline["label"].as_str()) {
                names.insert(id.to_owned(), label.to_owned());
            }
            for stage in pipeline["stages"].as_array().into_iter().flatten() {
                if let (Some(id), Some(label)) = (stage["id"].as_str(), stage["label"].as_str()) {
                    names.insert(id.to_owned(), label.to_owned());
                }
            }
        }
    }
    for deal in deals.iter_mut() {
        for key in ["pipeline", "stage", "pipelineId", "stageId"] {
            let Some(id) = deal[key].as_str().map(str::to_owned) else {
                continue;
            };
            if !(id.starts_with("pl_") || id.starts_with("ps_")) {
                continue;
            }
            let target = match key {
                "pipelineId" => "pipeline",
                "stageId" => "stage",
                other => other,
            };
            deal[target] = names
                .get(&id)
                .map_or(Value::Null, |name| Value::String(name.clone()));
        }
    }
}

/// 1 件を取り直す（一覧の応答には入っていない項目を詳細で出すため）。
pub fn fetch_record(token: &str, tenant: &Tenant, path: &str) -> Result<Value, String> {
    field_request("GET", path, token, &tenant.id, &tenant.platform_id)
        .call()
        .map_err(describe_error)?
        .into_json()
        .map_err(|e| format!("応答を読めません: {e}"))
}

/// A missing optional configuration is distinct from every other read failure.
pub fn fetch_optional_record(token: &str, tenant: &Tenant, path: &str) -> Result<Option<Value>, String> {
    match field_request("GET", path, token, &tenant.id, &tenant.platform_id).call() {
        Ok(response) => response.into_json().map(Some).map_err(|e| format!("応答を読めません: {e}")),
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(error) => Err(describe_error(error)),
    }
}

/// Native management writes. A successful 204/empty response is still a success.
/// The caller keeps the same idempotency key across token refreshes and retries.
pub fn mutate_record(
    token: &str,
    tenant: &Tenant,
    method: &str,
    path: &str,
    body: &Value,
    idempotency_key: Option<&str>,
) -> Result<Value, String> {
    if !matches!(method, "POST" | "PUT" | "PATCH" | "DELETE")
        || !path.starts_with('/') || path.starts_with("//") {
        return Err("操作の接続先を確認できません".into());
    }
    let mut request = field_request(method, path, token, &tenant.id, &tenant.platform_id)
        .set("Content-Type", "application/json");
    if let Some(key) = idempotency_key { request = request.set("Idempotency-Key", key); }
    let response = request.send_json(body.clone()).map_err(describe_error)?;
    if response.status() == 204 { return Ok(Value::Null); }
    let text = response.into_string().map_err(|_| "保存の応答を確認できませんでした。一覧を読み直してください".to_owned())?;
    if text.trim().is_empty() { return Ok(Value::Null); }
    serde_json::from_str(&text).map_err(|_| "保存の応答を確認できませんでした。一覧を読み直してください".into())
}

/// 戦略の読み込みの待ち時間。Web 版と同じく、外（Linear・Library）からの補完を含めて 55 秒まで待つ。
const STRATEGY_TIMEOUT: Duration = Duration::from_secs(55);
/// 戦略を続きのページまで読む上限。
const STRATEGY_MAX_PAGES: usize = 20;

/// 戦略「思想と行動」を読む。`nextCursor` があれば続きも読み、読んだページの応答をそのまま順に返す。
/// まとめるのは `Workspace::from_pages`（覚えておいたページからも同じようにツリーを作れるように）。
/// `department_id` が空でなければ、その事業部（組織）の範囲に絞る。
pub fn strategy_workspace(
    token: &str,
    tenant: &Tenant,
    department_id: &str,
) -> Result<Vec<Value>, String> {
    let mut pages: Vec<Value> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..STRATEGY_MAX_PAGES {
        let mut path = String::from(STRATEGY_WORKSPACE_PATH);
        path.push_str("?limit=100");
        if !department_id.is_empty() {
            path.push_str(&format!("&departmentId={}", encode_query(department_id)));
        }
        if let Some(cursor) = &cursor {
            path.push_str(&format!("&cursor={}", encode_query(cursor)));
        }
        let body: Value = field_request("GET", &path, token, &tenant.id, &tenant.platform_id)
            .timeout(STRATEGY_TIMEOUT)
            .call()
            .map_err(describe_error)?
            .into_json()
            .map_err(|e| format!("応答を読めません: {e}"))?;
        let page = crate::strategy::Workspace::from_value(&body);
        let next = page.next_cursor.clone().filter(|_| !page.complete);
        pages.push(body);
        match next {
            Some(next) if Some(&next) != cursor.as_ref() => cursor = Some(next),
            _ => break,
        }
    }
    if pages.is_empty() {
        return Err("応答を読めません".into());
    }
    Ok(pages)
}

/// 戦略「思想と行動」の API の場所。端末に覚えておくときの名前にも使う。
pub const STRATEGY_WORKSPACE_PATH: &str = "/v1/erp/strategy/workspace";
/// 戦略の進み具合の API の場所。
pub const STRATEGY_PROGRESS_PATH: &str = "/v1/erp/strategy/progress";

/// 戦略の 1 項目を読み直す（一覧には入っていない本文などを詳細で出すため）。
pub fn strategy_node(token: &str, tenant: &Tenant, id: &str) -> Result<Value, String> {
    let path = format!("/v1/erp/strategy/nodes/{}", encode_query(id));
    field_request("GET", &path, token, &tenant.id, &tenant.platform_id)
        .timeout(STRATEGY_TIMEOUT)
        .call()
        .map_err(describe_error)?
        .into_json()
        .map_err(|e| format!("応答を読めません: {e}"))
}

pub const STRATEGY_ME_PATH: &str = "/v1/erp/strategy/me";

/// 自分が責任者の目標・KR・施策・行動（渡されたもの・下の段がまだ無いもの）。
/// 読めなくてもツリーは出せるので、呼ぶ側で無視してよい。
pub fn strategy_me(token: &str, tenant: &Tenant) -> Result<Value, String> {
    field_request("GET", STRATEGY_ME_PATH, token, &tenant.id, &tenant.platform_id)
        .timeout(STRATEGY_TIMEOUT)
        .call()
        .map_err(describe_error)?
        .into_json()
        .map_err(|e| format!("応答を読めません: {e}"))
}

pub const STRATEGY_KNOWLEDGE_PATH: &str = "/v1/erp/strategy/knowledge";

/// 会社のナレッジ（ブランドガイドなど、ツリーとは別に持っておくこと）。
/// 読めなくてもツリーは出せるので、呼ぶ側で無視してよい。
pub fn strategy_knowledge(token: &str, tenant: &Tenant) -> Result<Value, String> {
    field_request("GET", STRATEGY_KNOWLEDGE_PATH, token, &tenant.id, &tenant.platform_id)
        .timeout(STRATEGY_TIMEOUT)
        .call()
        .map_err(describe_error)?
        .into_json()
        .map_err(|e| format!("応答を読めません: {e}"))
}

/// 戦略の進み具合（目標ごとの行動の数）。読めなくてもツリーは出せるので、呼ぶ側で無視してよい。
pub fn strategy_progress(token: &str, tenant: &Tenant, department_id: &str) -> Result<Value, String> {
    let mut path = String::from(STRATEGY_PROGRESS_PATH);
    if !department_id.is_empty() {
        path.push_str(&format!("?departmentId={}", encode_query(department_id)));
    }
    field_request("GET", &path, token, &tenant.id, &tenant.platform_id)
        .timeout(STRATEGY_TIMEOUT)
        .call()
        .map_err(describe_error)?
        .into_json()
        .map_err(|e| format!("応答を読めません: {e}"))
}

/// 現金出納帳の帳簿設定。まだ設定の API が無い環境（404）では `None`。
pub fn cash_book_settings(token: &str, tenant: &Tenant) -> Result<Option<Value>, String> {
    match field_request(
        "GET",
        "/v1/field/cash-book/settings",
        token,
        &tenant.id,
        &tenant.platform_id,
    )
    .call()
    {
        Ok(response) => response
            .into_json()
            .map(Some)
            .map_err(|e| format!("応答を読めません: {e}")),
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(error) => Err(describe_error(error)),
    }
}

/// JSON を送って JSON を受け取る（PUT / POST）。
pub fn send_json(
    token: &str,
    tenant: &Tenant,
    method: &str,
    path: &str,
    body: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    ureq::AgentBuilder::new()
        .timeout(timeout)
        .build()
        .request(method, &format!("{FIELD_API_BASE_URL}{path}"))
        .set("Authorization", &format!("Bearer {token}"))
        .set("x-operator-id", &tenant.id)
        .set("x-platform-id", &tenant.platform_id)
        .set("Accept", "application/json")
        .set("Content-Type", "application/json")
        .send_json(body.clone())
        .map_err(describe_error)?
        .into_json()
        .map_err(|e| format!("応答を読めません: {e}"))
}

/// 帳簿設定を保存し、保存後の設定（`{ data, version }`）を返す。
pub fn save_cash_book_settings(
    token: &str,
    tenant: &Tenant,
    data: &Value,
    expected_version: i64,
) -> Result<Value, String> {
    send_json(
        token,
        tenant,
        "PUT",
        "/v1/field/cash-book/settings",
        &json!({ "data": data, "expectedVersion": expected_version }),
        Duration::from_secs(15),
    )
    .map_err(|message| {
        if message.contains("（409）") {
            "ほかの端末で設定が保存されました。読み直してから入れ直してください。".into()
        } else {
            message
        }
    })
}

/// 店舗マスタ（帳簿を足すときに選ぶ）。
pub fn inventory_stores(token: &str, tenant: &Tenant) -> Result<Vec<Value>, String> {
    fetch_list(token, tenant, "/v1/field/inventory/stores", "items")
}

/// レジ管理表の日を読む（92 日まで）。返ってきた帳簿が頼んだものと違えば断る。
pub fn register_count_days(
    token: &str,
    tenant: &Tenant,
    from: &str,
    to: &str,
    book_id: &str,
) -> Result<Value, String> {
    let path = format!(
        "/v1/field/register-counts/days?from={from}&to={to}&book_id={}",
        encode_query(book_id)
    );
    let value = fetch_record(token, tenant, &path)?;
    if value["bookId"].as_str() != Some(book_id) {
        return Err(
            "店舗・レジ別の記録を読み込めませんでした。しばらくしてから再読み込みしてください。".into(),
        );
    }
    Ok(value)
}

/// レジ管理表の 1 日を保存し、新しい版を返す。
pub fn save_register_count_day(
    token: &str,
    tenant: &Tenant,
    date: &str,
    data: &Value,
    expected_version: Option<i64>,
    book_id: &str,
) -> Result<i64, SaveError> {
    let body = json!({ "bookId": book_id, "data": data, "expectedVersion": expected_version });
    let response = field_request(
        "PUT",
        &format!("/v1/field/register-counts/days/{date}"),
        token,
        &tenant.id,
        &tenant.platform_id,
    )
    .set("Content-Type", "application/json")
    .send_json(body);
    match response {
        Ok(response) => {
            let value: Value = response
                .into_json()
                .map_err(|e| SaveError::Other(format!("応答を読めません: {e}")))?;
            value["version"]
                .as_i64()
                .ok_or_else(|| SaveError::Other("応答の形が想定と違います".into()))
        }
        Err(ureq::Error::Status(409, _)) => Err(SaveError::Conflict),
        Err(error) => Err(SaveError::Other(describe_error(error))),
    }
}

/// 売上台帳（確定済み、1 日分）。`receipt_id` を付けるとその伝票にひもづくものだけ。
pub fn sales_ledger(token: &str, tenant: &Tenant, date: &str, receipt_id: &str) -> Result<Value, String> {
    fetch_record(
        token,
        tenant,
        &format!(
            "/v1/sales-ledger?group_by=day&date_from={date}&date_to={date}&status=confirmed&receipt_id={}",
            encode_query(receipt_id)
        ),
    )
}

/// 気象庁の予報（府県予報区ごとの JSON）。
pub fn jma_forecast(office_code: &str) -> Result<Value, String> {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(8))
        .build()
        .get(&format!(
            "https://www.jma.go.jp/bosai/forecast/data/forecast/{}.json",
            encode_query(office_code)
        ))
        .call()
        .map_err(|_| "天気を取得できませんでした。".to_owned())?
        .into_json()
        .map_err(|_| "天気を取得できませんでした。".to_owned())
}

/// レシートを種類ごとに読む（アップロードした日の範囲。1 回 200 件まで）。`(一覧, 打ち切られたか)`。
pub fn list_receipts(
    token: &str,
    tenant: &Tenant,
    receipt_type: &str,
    from: &str,
    to: &str,
) -> Result<(Vec<Value>, bool), String> {
    let path = format!(
        "/v1/field/receipts?receipt_type={receipt_type}&date_from={}&date_to={}",
        encode_query(&format!("{from}T00:00:00+09:00")),
        encode_query(&format!("{to}T23:59:59+09:00")),
    );
    let mut body = fetch_record(token, tenant, &path)?;
    match body["items"].take() {
        Value::Array(items) => {
            let truncated = items.len() >= 200;
            Ok((items, truncated))
        }
        _ => Err("応答の形が想定と違います".into()),
    }
}

/// 1 枚のレシート（読み取りが終わったか見るため）。
pub fn get_receipt(token: &str, tenant: &Tenant, id: &str) -> Result<Value, String> {
    fetch_record(token, tenant, &format!("/v1/field/receipts/{}", encode_query(id)))
}

/// どこかの出納帳（またはレジ管理表）にもう入っているレシート。
pub fn receipt_uses(
    token: &str,
    tenant: &Tenant,
    ids: &[String],
    register_count: bool,
) -> Result<Vec<String>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut body = json!({ "receiptIds": ids });
    if register_count {
        body["registerCount"] = json!(true);
    }
    let value = send_json(
        token,
        tenant,
        "POST",
        "/v1/field/cash-book/receipt-uses",
        &body,
        Duration::from_secs(15),
    )?;
    Ok(value["receiptIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect())
}

/// レシートの写真・PDF を上げる（読み取りはサーバーで始まる）。同じファイルなら前のものが返る。
pub fn upload_receipt(
    token: &str,
    tenant: &Tenant,
    name: &str,
    content_type: &str,
    bytes: &[u8],
    receipt_type: &str,
    payer_kind: Option<&str>,
) -> Result<Value, String> {
    let boundary = format!("----whisker{:x}", bytes.len() ^ 0x5eed_cafe);
    let safe_name: String = name.chars().filter(|c| *c != '"' && *c != '\r' && *c != '\n').collect();
    let mut body: Vec<u8> = Vec::with_capacity(bytes.len() + 512);
    if let Some(payer) = payer_kind {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"payer_kind\"\r\n\r\n{payer}\r\n").as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"receipt_type\"\r\n\r\n{receipt_type}\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\n\
             Content-Type: {content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    field_request("POST", "/v1/field/receipts/upload", token, &tenant.id, &tenant.platform_id)
        .timeout(Duration::from_secs(60))
        .set("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
        .send_bytes(&body)
        .map_err(|error| match error {
            ureq::Error::Status(413, _) => "ファイルが大きすぎます。写真を小さくしてください".into(),
            other => describe_error(other),
        })?
        .into_json()
        .map_err(|e| format!("応答を読めません: {e}"))
}

/// The attendance import contract uses scalar form parts and one CSV file.
pub fn upload_management_csv(
    token: &str,
    tenant: &Tenant,
    path: &str,
    fields: &Value,
    name: &str,
    bytes: &[u8],
) -> Result<Value, String> {
    if !matches!(
        path,
        "/v1/erp/hrm/attendance-sources/jobcan/csv-imports"
            | "/v1/erp/hrm/attendance-sources/jobcan/csv-imports/preview"
    ) {
        return Err("取込先を確認できません".into());
    }
    upload_management_file(
        token,
        tenant,
        path,
        fields,
        name,
        "text/csv",
        bytes,
        Duration::from_secs(120),
    )
}

fn upload_management_file(
    token: &str,
    tenant: &Tenant,
    path: &str,
    fields: &Value,
    name: &str,
    content_type: &str,
    bytes: &[u8],
    timeout: Duration,
) -> Result<Value, String> {
    let mut random = [0_u8; 16];
    getrandom::getrandom(&mut random).map_err(|_| "ファイル送信を準備できませんでした")?;
    let boundary = format!(
        "field-{}",
        random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let mut body = Vec::with_capacity(bytes.len() + 2048);
    for (key, value) in fields.as_object().ok_or("取込条件を確認してください")? {
        if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err("取込条件の形式が不正です".into());
        }
        let value = value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string());
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    let name: String = name
        .chars()
        .filter(|c| !matches!(c, '"' | '\r' | '\n' | '\\'))
        .collect();
    body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: {content_type}\r\n\r\n").as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    field_request("POST", path, token, &tenant.id, &tenant.platform_id)
        .timeout(timeout)
        .set(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        )
        .send_bytes(&body)
        .map_err(describe_error)?
        .into_json()
        .map_err(|_| "ファイル送信の応答を読み取れませんでした".into())
}

/// A document is only extracted here. Saving the reviewed record is a separate action.
pub fn extract_management_document(
    token: &str,
    tenant: &Tenant,
    entity: &str,
    schema: &Value,
    name: &str,
    content_type: &str,
    bytes: &[u8],
) -> Result<Value, String> {
    if entity != "quotation" {
        return Err("この種類の書類取込には対応していません".into());
    }
    if !matches!(
        content_type,
        "image/jpeg" | "image/png" | "image/heic" | "image/heif" | "application/pdf"
    ) {
        return Err("写真またはPDFを選択してください".into());
    }
    let fields = json!({"schema": schema});
    upload_management_file(
        token,
        tenant,
        &format!("/v1/field/ocr/{entity}/draft"),
        &fields,
        name,
        content_type,
        bytes,
        Duration::from_secs(90),
    )
}

/// 証憑OCRの一覧（新しい順に 200 件まで）。`receipt_type` / `status` は空なら絞らない。
pub fn search_receipts(
    token: &str,
    tenant: &Tenant,
    receipt_type: &str,
    status: &str,
    unprocessed: bool,
) -> Result<(Vec<Value>, bool), String> {
    let mut query = Vec::new();
    if !receipt_type.is_empty() {
        query.push(format!("receipt_type={}", encode_query(receipt_type)));
    }
    if !status.is_empty() {
        query.push(format!("status={}", encode_query(status)));
    }
    if unprocessed {
        query.push("unprocessed=true".to_owned());
    }
    let path = if query.is_empty() {
        "/v1/field/receipts".to_owned()
    } else {
        format!("/v1/field/receipts?{}", query.join("&"))
    };
    let mut body = fetch_record(token, tenant, &path)?;
    match body["items"].take() {
        Value::Array(items) => {
            let truncated = items.len() >= 200;
            Ok((items, truncated))
        }
        _ => Err("応答の形が想定と違います".into()),
    }
}

/// 証憑を読み直す。`receipt_type` を渡すと、その種別に変えて読み直す。
pub fn reprocess_receipt(
    token: &str,
    tenant: &Tenant,
    id: &str,
    receipt_type: Option<&str>,
) -> Result<Value, String> {
    let body = match receipt_type {
        Some(t) => json!({ "receiptType": t }),
        None => json!({}),
    };
    send_json(
        token,
        tenant,
        "POST",
        &format!("/v1/field/receipts/{}/reprocess", encode_query(id)),
        &body,
        Duration::from_secs(120),
    )
}

/// 重複候補の証憑を、別の取引として登録する。
pub fn confirm_distinct_receipt(token: &str, tenant: &Tenant, id: &str) -> Result<Value, String> {
    send_json(
        token,
        tenant,
        "POST",
        &format!("/v1/field/receipts/{}/confirm-distinct", encode_query(id)),
        &json!({}),
        Duration::from_secs(30),
    )
}

/// 使える経費科目 `(id, 名前)`。
pub fn expense_categories(token: &str, tenant: &Tenant) -> Result<Vec<(String, String)>, String> {
    let body = fetch_record(token, tenant, "/v1/erp/expense-categories")?;
    Ok(body["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["isActive"].as_bool().unwrap_or(true))
        .filter_map(|c| {
            Some((
                c["id"].as_str()?.to_owned(),
                c["name"].as_str().unwrap_or("").to_owned(),
            ))
        })
        .collect())
}

/// 証憑から経費を起票する（何度呼んでも 1 件）。`{ created, expense, receipt }` が返る。
pub fn book_receipt_expense(
    token: &str,
    tenant: &Tenant,
    id: &str,
    input: &Value,
) -> Result<Value, String> {
    send_json(
        token,
        tenant,
        "POST",
        &format!("/v1/field/receipts/{}/expense", encode_query(id)),
        input,
        Duration::from_secs(30),
    )
}

/// 証憑を仕入台帳（`sales` なら売上台帳）へ反映する。反映した件数を返す。
pub fn ledger_from_receipt(
    token: &str,
    tenant: &Tenant,
    id: &str,
    sales: bool,
) -> Result<usize, String> {
    let base = if sales {
        "/v1/sales-ledger"
    } else {
        "/v1/purchase-ledger"
    };
    let value = send_json(
        token,
        tenant,
        "POST",
        &format!("{base}/from-receipt/{}", encode_query(id)),
        &json!({}),
        Duration::from_secs(30),
    )?;
    Ok(if sales {
        value["items"].as_array().map_or(0, Vec::len)
    } else {
        value["createdCount"].as_u64().unwrap_or(0) as usize
    })
}

/// レシートの読み取りを直す（金額・支払先・日付など）。直したレシートが返る。
pub fn correct_receipt(token: &str, tenant: &Tenant, id: &str, reading: &Value) -> Result<Value, String> {
    send_json(
        token,
        tenant,
        "PATCH",
        &format!("/v1/field/receipts/{}/reading", encode_query(id)),
        reading,
        Duration::from_secs(30),
    )
}

/// 商品 1 つ（締めレシートを売上項目に振り分けるのに使う）。
pub fn get_product(token: &str, tenant: &Tenant, id: &str) -> Result<Value, String> {
    fetch_record(token, tenant, &format!("/v1/order/products/{}", encode_query(id)))
}

/// 店舗マスタに店舗を 1 つ登録する（帳簿を足すには店舗が要る）。
pub fn create_store(token: &str, tenant: &Tenant, name: &str) -> Result<Value, String> {
    send_json(
        token,
        tenant,
        "POST",
        "/v1/field/inventory/stores",
        &json!({ "name": name, "address": null, "businessHours": null, "posLocationId": null }),
        Duration::from_secs(15),
    )
}

/// 商品マスタを探す（売上項目との連携に使う）。`(商品, 続きがあるか)`。
pub fn search_products(
    token: &str,
    tenant: &Tenant,
    query: &str,
    offset: usize,
) -> Result<(Vec<Value>, bool), String> {
    let mut path = format!("/v1/order/products?limit=20&offset={offset}");
    if !query.trim().is_empty() {
        path.push_str("&q=");
        path.push_str(&encode_query(query.trim()));
    }
    let mut body = fetch_record(token, tenant, &path)?;
    let more = body["hasNextPage"].as_bool().unwrap_or(false);
    match body["items"].take() {
        Value::Array(items) => Ok((items, more)),
        _ => Err("応答の形が想定と違います".into()),
    }
}

/// 印刷形式の案を AI に作ってもらう。`document` は参考帳票（base64 と PDF のページ）。
pub fn suggest_cash_book_print(
    token: &str,
    tenant: &Tenant,
    instructions: &str,
    current: &Value,
    document: Option<(String, Option<u32>)>,
) -> Result<Value, String> {
    let mut body = json!({ "instructions": instructions, "current": current });
    let timeout = if let Some((base64, page)) = document {
        body["document"] = json!({ "base64": base64 });
        if let Some(page) = page {
            body["document"]["page"] = json!(page);
        }
        Duration::from_secs(90)
    } else {
        Duration::from_secs(30)
    };
    send_json(
        token,
        tenant,
        "POST",
        "/v1/field/cash-book/print-suggestions",
        &body,
        timeout,
    )
}

/// 現金出納帳の日を `from`〜`to`（両端を含む、92 日まで）読む。
/// `book_id` が無ければ従来の帳簿（店舗・レジを分ける前）。
pub fn cash_book_days(
    token: &str,
    tenant: &Tenant,
    from: &str,
    to: &str,
    book_id: Option<&str>,
) -> Result<Value, String> {
    let mut path = format!("/v1/field/cash-book/days?from={from}&to={to}");
    if let Some(id) = book_id {
        path.push_str("&book_id=");
        path.push_str(&encode_query(id));
    }
    fetch_record(token, tenant, &path)
}

/// 出納帳の保存が断られた理由。
#[derive(Clone, Debug, PartialEq)]
pub enum SaveError {
    /// ほかの端末が先にこの日を保存した（版が合わない）。
    Conflict,
    /// 行に入れたレシートが、すでにほかの日（`date`）の出納帳に入っている。
    ReceiptUsed { receipt_id: String, date: String },
    Other(String),
}

/// 現金出納帳の 1 日を保存し、新しい版を返す。`expected_version` は編集を始めたときの版
/// （一度も保存していない日は `None`）。合わなければ `SaveError::Conflict`。
pub fn save_cash_book_day(
    token: &str,
    tenant: &Tenant,
    date: &str,
    data: &Value,
    expected_version: Option<i64>,
    book_id: Option<&str>,
) -> Result<i64, SaveError> {
    let mut body = json!({ "data": data, "expectedVersion": expected_version });
    if let Some(id) = book_id {
        body["bookId"] = json!(id);
    }
    let response = field_request(
        "PUT",
        &format!("/v1/field/cash-book/days/{date}"),
        token,
        &tenant.id,
        &tenant.platform_id,
    )
    .set("Content-Type", "application/json")
    .send_json(body);
    match response {
        Ok(response) => {
            let value: Value = response
                .into_json()
                .map_err(|e| SaveError::Other(format!("応答を読めません: {e}")))?;
            value["version"]
                .as_i64()
                .ok_or_else(|| SaveError::Other("応答の形が想定と違います".into()))
        }
        Err(ureq::Error::Status(409, response)) => {
            let body: Value = response.into_json().unwrap_or(Value::Null);
            Err(receipt_used(body["message"].as_str().unwrap_or(""))
                .map_or(SaveError::Conflict, |(receipt_id, date)| {
                    SaveError::ReceiptUsed { receipt_id, date }
                }))
        }
        Err(error) => Err(SaveError::Other(describe_error(error))),
    }
}

/// サーバーの文言（cash_book_api.rs の receipt_used_message）からレシートと日を取り出す。
fn receipt_used(message: &str) -> Option<(String, String)> {
    let rest = message.split("receipt ").nth(1)?;
    let (receipt_id, rest) = rest.split_once(" is already on the cash book for ")?;
    let date: String = rest.chars().take(10).collect();
    let valid = date.len() == 10 && date.chars().filter(|c| *c == '-').count() == 2;
    valid.then(|| (receipt_id.to_owned(), date))
}

pub(crate) fn encode_query(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Field Agent の execute だけを流す Worker。本番 API は応答をため込む（Lambda）ので、
/// Web 版（apps/client/src/api/field-stream-url.ts）と同じくこちらへ送る。
const AGENT_STREAM_BASE_URL: &str = "https://field-agent-stream.txcloud.app";

/// Field Agent から届いた 1 つの知らせ。
pub enum AgentEvent {
    /// 返事の文の続き。`kind` が変わったら別の段落として扱う。
    Text { kind: String, text: String },
    /// 操作を始めた。
    ToolStart { id: String, label: String },
    /// 操作が終わった。
    ToolDone { id: String, label: String, ok: bool },
    /// 最後のまとめ（文として流れてこなかったときだけ出す）。
    Completion(String),
    /// 途中で失敗した。
    Failed(String),
    /// アクセストークンを取り直した。画面側はこれを覚えておく。
    Renewed(String),
    /// 添付ファイルを Field へ上げ終えた。次の回からもこの会話で使えるよう覚えておく。
    Attached(Vec<AgentFile>),
}

/// Field Agent の会話を 1 つ作り、その ID（`as_…`）を返す。
pub fn agent_session(token: &str, tenant: &Tenant) -> Result<String, String> {
    let value: Value = field_request(
        "POST",
        "/v1/field/agent/sessions",
        token,
        &tenant.id,
        &tenant.platform_id,
    )
    .send_json(json!({}))
    .map_err(describe_error)?
    .into_json()
    .map_err(|e| format!("応答を読めません: {e}"))?;
    value["session_id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "会話を始められませんでした".into())
}

/// 会話で今動いている返事を、Field の側でも止めてもらう。
/// こちらが読むのをやめても、サーバーは次の知らせが来るまで気づかないため。
/// 古い Field にはこの口がない（404）が、次の頼みは Field が前の返事を止めてから流す。
pub fn agent_cancel(token: &str, tenant: &Tenant, session: &str) -> Result<(), String> {
    field_request(
        "POST",
        &format!("/v1/field/agent/sessions/{session}/cancel"),
        token,
        &tenant.id,
        &tenant.platform_id,
    )
    .send_json(json!({}))
    .map_err(describe_error)?;
    Ok(())
}

/// Field Agent に 1 つ頼み、返事を少しずつ `emit` に渡す（SSE）。
/// 道具（Field の操作）はサーバー側で実行され、その経過も届く。
/// `cancel` が立ったら、次の知らせを受けたところで読むのをやめる。
pub fn agent_stream(
    token: &str,
    tenant: &Tenant,
    session: &str,
    task: &str,
    files: &[AgentFile],
    inline: &[Value],
    cancel: &std::sync::atomic::AtomicBool,
    emit: impl Fn(AgentEvent),
) -> Result<(), String> {
    use std::io::BufRead;
    use std::sync::atomic::Ordering;

    // 止められた頼みは、サーバーへ送らない（送ると操作が実行されてしまう）。
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }

    let response = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        // 操作の実行中は何も届かないことがあるので、1 回の待ちは長めにとる。
        .timeout_read(Duration::from_secs(150))
        .build()
        .post(&format!(
            "{AGENT_STREAM_BASE_URL}/v1/field/agent/sessions/{session}/execute"
        ))
        .set("Authorization", &format!("Bearer {token}"))
        .set("x-operator-id", &tenant.id)
        .set("x-platform-id", &tenant.platform_id)
        .set("Accept", "text/event-stream")
        .send_json(json!({
            "task": task,
            "page": "/mobile",
            "server_tools": true,
            "attachments": inline,
            "files": files,
            "allowed_jobs": [],
        }))
        .map_err(describe_error)?;

    let mut reader = std::io::BufReader::new(response.into_reader());
    let mut line = String::new();
    let mut data = String::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|e| format!("通信が切れました: {e}"))?;
        if read == 0 {
            return Ok(());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = trimmed.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            continue;
        }
        if !trimmed.is_empty() || data.is_empty() {
            continue;
        }
        let event: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
        data.clear();
        let kind = event["type"].as_str().unwrap_or_default();
        match kind {
            "say" | "assistant" | "ask" => {
                if let Some(text) = event["text"].as_str() {
                    emit(AgentEvent::Text {
                        kind: kind.to_owned(),
                        text: text.to_owned(),
                    });
                }
            }
            "tool_call_pending" => emit(AgentEvent::ToolStart {
                id: event["tool_id"].as_str().unwrap_or_default().to_owned(),
                label: tool_label(&event),
            }),
            "field_tool" => emit(AgentEvent::ToolDone {
                id: event["tool_id"].as_str().unwrap_or_default().to_owned(),
                label: tool_label(&event),
                ok: event["state"].as_str() != Some("error"),
            }),
            "attempt_completion" => {
                if let Some(result) = event["result"].as_str() {
                    emit(AgentEvent::Completion(result.to_owned()));
                }
            }
            "error" => {
                let reason = event["message"]
                    .as_str()
                    .or_else(|| event["error"].as_str())
                    .unwrap_or_default();
                emit(AgentEvent::Failed(if reason.is_empty() {
                    "Field Agent が途中で止まりました".into()
                } else {
                    format!("Field Agent が途中で止まりました（{reason}）")
                }));
                return Ok(());
            }
            "done" => return Ok(()),
            _ => {}
        }
    }
}

/// 操作の名前を、画面に出す言葉にする（Web 版の toolLabel と同じ考え方。ID は出さない）。
fn tool_label(event: &Value) -> String {
    let args = match &event["args"] {
        Value::String(text) => serde_json::from_str(text).unwrap_or(Value::Null),
        other => other.clone(),
    };
    let arg = |key: &str| args[key].as_str().unwrap_or_default().to_owned();
    match event["tool_name"].as_str().unwrap_or_default() {
        "field_search_operations" => format!("操作を探す：{}", arg("query")),
        "field_describe_operation" => "使い方を確認".into(),
        "field_read_attachment" => "添付ファイルを読む".into(),
        "field_upload_attachment" => "添付ファイルを送る".into(),
        "field_execute_operation" => {
            let operation = &event["operation"];
            let summary = operation["summary"].as_str().filter(|s| !s.is_empty());
            match summary {
                Some(summary) => summary.to_owned(),
                None => match operation["method"].as_str().unwrap_or("GET") {
                    "GET" => "データを読む".into(),
                    _ => "データを書き込む".into(),
                },
            }
        }
        "" => "操作".into(),
        other => other.replace('_', " "),
    }
}

/// Agent に渡すファイル。先に Field へ上げておき、その置き場所（id）で渡す。
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct AgentFile {
    pub id: String,
    pub name: String,
    pub content_type: String,
    pub size: u64,
}

/// 1 回で送れる大きさ。これより大きいファイルは、預け先の URL を受け取って直接上げる。
const RELAY_UPLOAD_BYTES: usize = 4_500_000;

/// Agent に渡すファイルを Field に上げ、置き場所の id を返す。
pub fn upload_attachment(
    token: &str,
    tenant: &Tenant,
    name: &str,
    content_type: &str,
    bytes: &[u8],
) -> Result<String, String> {
    let request = |method: &str, path: &str| {
        field_request(method, path, token, &tenant.id, &tenant.platform_id)
            .timeout(Duration::from_secs(120))
    };
    if bytes.len() <= RELAY_UPLOAD_BYTES {
        let response: Value = request("POST", "/v1/field/agent/attachments/upload")
            .query("name", name)
            .query("content_type", content_type)
            .set("Content-Type", "application/octet-stream")
            .send_bytes(bytes)
            .map_err(describe_error)?
            .into_json()
            .map_err(|e| e.to_string())?;
        return attachment_id(&response);
    }
    let created: Value = request("POST", "/v1/field/agent/attachments")
        .send_json(json!({ "name": name, "content_type": content_type, "size": bytes.len() }))
        .map_err(describe_error)?
        .into_json()
        .map_err(|e| e.to_string())?;
    let id = attachment_id(&created)?;
    let url = created["upload_url"]
        .as_str()
        .ok_or("ファイルの預け先が返ってきませんでした")?;
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(300))
        .build()
        .put(url)
        .set("content-type", content_type)
        .send_bytes(bytes)
        .map_err(|e| format!("ファイルを上げられませんでした: {e}"))?;
    request("POST", "/v1/field/agent/attachments/confirm")
        .send_json(json!({ "attachment_id": id }))
        .map_err(describe_error)?;
    Ok(id)
}

fn attachment_id(response: &Value) -> Result<String, String> {
    response["attachment_id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "ファイルの置き場所が返ってきませんでした".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_receipt_used_message() {
        let message = "receipt rc_01abc is already on the cash book for 2026-11-03; remove it from that day first";
        assert_eq!(receipt_used(message), Some(("rc_01abc".into(), "2026-11-03".into())));
        assert_eq!(receipt_used("expectedVersion does not match"), None);
        assert_eq!(encode_query("a b/é"), "a%20b%2F%C3%A9");
    }

    fn rejected(kind: &str) -> CognitoFailure {
        CognitoFailure::Rejected { kind: kind.into(), message: Some("rejected".into()) }
    }

    #[test]
    fn code_challenge_then_code_signs_in() {
        let calls = std::cell::RefCell::new(Vec::new());
        let call = |target: &str, body: Value| {
            calls.borrow_mut().push((target.to_owned(), body));
            Ok(match target {
                "InitiateAuth" => json!({
                    "ChallengeName": "SOFTWARE_TOKEN_MFA",
                    "Session": "sess-1",
                    "ChallengeParameters": { "USER_ID_FOR_SRP": "user-sub-1" },
                }),
                _ => json!({
                    "AuthenticationResult": { "AccessToken": "access-1", "RefreshToken": "refresh-1" },
                }),
            })
        };

        let Ok(SignIn::NeedsCode(challenge)) = sign_in_with(&call, "a@example.com", "pw") else {
            panic!("確認コードの画面に進むはず");
        };
        assert_eq!(
            challenge,
            CodeChallenge { session: "sess-1".into(), username: "user-sub-1".into() }
        );

        let session = confirm_code_with(&call, &challenge, "123456").expect("サインインできるはず");
        assert_eq!(session.access_token, "access-1");
        assert_eq!(session.refresh_token.as_deref(), Some("refresh-1"));

        let calls = calls.borrow();
        let (target, body) = &calls[1];
        assert_eq!(target, "RespondToAuthChallenge");
        assert_eq!(
            body,
            &json!({
                "ChallengeName": "SOFTWARE_TOKEN_MFA",
                "ClientId": COGNITO_CLIENT_ID,
                "Session": "sess-1",
                "ChallengeResponses": { "USERNAME": "user-sub-1", "SOFTWARE_TOKEN_MFA_CODE": "123456" },
            })
        );
    }

    #[test]
    fn challenge_without_user_id_uses_typed_name() {
        let call = |_: &str, _: Value| {
            Ok(json!({ "ChallengeName": "SOFTWARE_TOKEN_MFA", "Session": "s", "ChallengeParameters": {} }))
        };
        let Ok(SignIn::NeedsCode(challenge)) = sign_in_with(&call, "a@example.com", "pw") else {
            panic!("確認コードの画面に進むはず");
        };
        assert_eq!(challenge.username, "a@example.com");
    }

    #[test]
    fn wrong_or_expired_code() {
        let challenge = CodeChallenge { session: "s".into(), username: "u".into() };
        let wrong = |_: &str, _: Value| Err(rejected("CodeMismatchException"));
        let error = confirm_code_with(&wrong, &challenge, "000000").err().unwrap();
        assert_eq!(error, CodeError::WrongCode);
        assert_eq!(error.message(), WRONG_CODE);

        for kind in ["NotAuthorizedException", "ExpiredCodeException"] {
            let expired = move |_: &str, _: Value| Err(rejected(kind));
            assert_eq!(confirm_code_with(&expired, &challenge, "000000").err(), Some(CodeError::Expired));
        }
    }

    fn query_value(url: &str, key: &str) -> Option<String> {
        let query = url.split_once('?')?.1;
        query.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == key).then(|| decode_query(v))
        })
    }

    #[test]
    fn web_sign_in_urls() {
        let google = web_sign_in_url(WebMethod::Google, "st", "ch");
        assert!(google.starts_with("https://auth-pool.n1.tachy.one/oauth2/authorize?"));
        assert_eq!(query_value(&google, "identity_provider").as_deref(), Some("Google"));
        assert_eq!(query_value(&google, "prompt").as_deref(), Some("select_account"));
        assert_eq!(
            query_value(&google, "redirect_uri").as_deref(),
            Some("tachyonfield-whisker://auth/callback")
        );
        assert!(REDIRECT_URI.starts_with(&format!("{REDIRECT_SCHEME}://")));
        assert_eq!(query_value(&google, "response_type").as_deref(), Some("code"));
        assert_eq!(query_value(&google, "code_challenge_method").as_deref(), Some("S256"));
        assert_eq!(query_value(&google, "scope").as_deref(), Some(SCOPES));
        assert_eq!(query_value(&google, "state").as_deref(), Some("st"));

        let passkey = web_sign_in_url(WebMethod::Passkey, "st", "ch");
        assert_eq!(query_value(&passkey, "identity_provider"), None);
        assert_eq!(query_value(&passkey, "prompt").as_deref(), Some("login"));
    }

    #[test]
    fn pkce_challenge_matches_rfc_7636() {
        // RFC 7636 付録 B の例。
        assert_eq!(
            code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let started = start_web_sign_in(WebMethod::Passkey).unwrap();
        assert_eq!(query_value(&started.url, "state").as_deref(), Some(started.state.as_str()));
        assert_eq!(
            query_value(&started.url, "code_challenge"),
            Some(code_challenge(&started.verifier))
        );
    }

    #[test]
    fn reads_web_callback() {
        assert_eq!(
            read_web_callback("tachyonfield-whisker://auth/callback?code=abc%2D1&state=st", "st"),
            Ok("abc-1".into())
        );
        assert!(read_web_callback("tachyonfield-whisker://auth/callback?code=abc&state=other", "st").is_err());
        assert!(read_web_callback("tachyonfield-whisker://auth/callback?error=access_denied&state=st", "st").is_err());
        assert!(read_web_callback("evil://auth/callback?code=abc&state=st", "st").is_err());
        assert!(read_web_callback("tachyon-native://auth/callback?code=abc&state=st", "st").is_err());
        assert!(read_web_callback("tachyonfield-whisker://auth/callbackx?code=abc&state=st", "st").is_err());
        let session = session_from_token_response(&json!({ "access_token": "a", "refresh_token": "r" })).unwrap();
        assert_eq!((session.access_token.as_str(), session.refresh_token.as_deref()), ("a", Some("r")));
    }

    #[test]
    fn code_must_be_six_digits() {
        assert!(is_complete_code("012345"));
        assert!(!is_complete_code("12345"));
        assert!(!is_complete_code("12345a"));
        assert!(!is_complete_code("１２３４５６"));
    }
}
