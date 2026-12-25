mod category_limits;
mod credit_dates;
mod credit_statements;
mod crypto;
mod currency;
mod db;
mod dev_log;
mod entity;
mod federation;
mod financial_planning;
mod handlers;
mod installment_state;
mod investment_funds;
mod market_data;
mod password_attempts;
mod privacy;
mod qr;
mod site_footer;
mod sms_templates;
mod version;

use std::{
    collections::{HashMap, VecDeque},
    env, process,
    sync::{Arc, RwLock},
    time::Instant,
};

use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use sea_orm::{DatabaseConnection, EntityTrait};
use sha2::{Digest, Sha256};

use crypto::Dek;
use entity::meta;
use webauthn_rs::prelude::{
    Passkey, PasskeyAuthentication, PasskeyRegistration, Url, Webauthn, WebauthnBuilder,
};

const SESSION_COOKIE: &str = "haruka_session";
const DEFAULT_LISTEN_ADDR: &str = "127.0.0.1:3000";

fn port_addr(value: &str, source: &str) -> Result<String, String> {
    let port = value
        .parse::<u16>()
        .map_err(|_| format!("{source} 必须是 1 到 65535 之间的端口号"))?;
    if port == 0 {
        return Err(format!("{source} 不能为 0"));
    }
    Ok(format!("0.0.0.0:{port}"))
}

fn required_arg(args: &mut impl Iterator<Item = String>, option: &str) -> Result<String, String> {
    args.next()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("{option} 后面缺少值"))
}

fn print_usage() {
    println!(
        "haruka\n\n用法：\n  haruka [--listen <地址:端口> | --port <端口>]\n\n参数：\n  --listen <地址:端口>  精确指定监听地址，例如 127.0.0.1:3000\n  --port <端口>         监听 0.0.0.0:<端口>\n  -h, --help            显示帮助\n\n环境变量：\n  LISTEN_ADDR           精确指定监听地址\n  PORT                  监听 0.0.0.0:<端口>\n  SMS_API_TOKEN         /api/sms 的 Bearer Token（默认 AppleToken）\n\n优先级：命令行参数 > LISTEN_ADDR > PORT > 127.0.0.1:3000"
    );
}

fn resolve_listen_addr() -> Result<String, String> {
    let mut listen = None;
    let mut port = None;
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--listen" => listen = Some(required_arg(&mut args, "--listen")?),
            "--port" => port = Some(required_arg(&mut args, "--port")?),
            "-h" | "--help" => {
                print_usage();
                process::exit(0);
            }
            _ if arg.starts_with("--listen=") => {
                let value = arg.trim_start_matches("--listen=").trim();
                if value.is_empty() {
                    return Err("--listen 后面缺少值".to_string());
                }
                listen = Some(value.to_string());
            }
            _ if arg.starts_with("--port=") => {
                let value = arg.trim_start_matches("--port=").trim();
                if value.is_empty() {
                    return Err("--port 后面缺少值".to_string());
                }
                port = Some(value.to_string());
            }
            _ => return Err(format!("未知参数：{arg}")),
        }
    }

    match (listen, port) {
        (Some(_), Some(_)) => Err("--listen 和 --port 不能同时使用".to_string()),
        (Some(addr), None) => Ok(addr),
        (None, Some(value)) => port_addr(&value, "--port"),
        (None, None) => match env::var("LISTEN_ADDR") {
            Ok(addr) if addr.trim().is_empty() => Err("LISTEN_ADDR 不能为空".to_string()),
            Ok(addr) => Ok(addr),
            Err(env::VarError::NotPresent) => match env::var("PORT") {
                Ok(value) => port_addr(value.trim(), "PORT"),
                Err(env::VarError::NotPresent) => Ok(DEFAULT_LISTEN_ADDR.to_string()),
                Err(env::VarError::NotUnicode(_)) => Err("PORT 不是有效文本".to_string()),
            },
            Err(env::VarError::NotUnicode(_)) => Err("LISTEN_ADDR 不是有效文本".to_string()),
        },
    }
}

fn default_passkey_origin(addr: &str) -> String {
    let port = addr
        .rsplit_once(':')
        .and_then(|(_, value)| value.parse::<u16>().ok())
        .unwrap_or(3000);
    format!("http://localhost:{port}")
}

#[derive(Clone)]
pub struct SessionDek(pub Dek);

#[derive(Clone)]
pub struct AppState {
    pub db: DatabaseConnection,
    pub developer_sessions: Arc<parking_lot::RwLock<std::collections::HashSet<String>>>,
    pub started_at: Instant,
    pub listen_addr: String,
    sessions: Arc<RwLock<HashMap<String, Dek>>>,
    pub(crate) password_attempts: Arc<tokio::sync::Mutex<password_attempts::Attempts>>,
    pub(crate) privacy: Arc<tokio::sync::Mutex<privacy::PrivacyState>>,
    pub balance_writes: Arc<tokio::sync::Mutex<()>>,
    pub(crate) fund_migration_ready: Arc<tokio::sync::OnceCell<()>>,
    fx_client: reqwest::Client,
    fx_fetches: Arc<tokio::sync::Mutex<()>>,
    market_client: reqwest::Client,
    market_fetches: Arc<tokio::sync::Mutex<()>>,
    sms_api_token_hash: Arc<String>,
    pub(crate) pending_sms: Arc<tokio::sync::Mutex<VecDeque<handlers::investments::PendingSms>>>,
    webauthn: Arc<Webauthn>,
    passkey_registrations:
        Arc<tokio::sync::Mutex<HashMap<String, (Instant, PasskeyRegistration, String)>>>,
    passkey_enrollments:
        Arc<tokio::sync::Mutex<HashMap<String, (Instant, PasskeyAuthentication, Passkey, String)>>>,
    passkey_authentications:
        Arc<tokio::sync::Mutex<HashMap<String, (Instant, PasskeyAuthentication)>>>,
    passkey_repairs: Arc<tokio::sync::Mutex<HashMap<String, (Instant, i64, Dek)>>>,
}

impl AppState {
    pub fn create_session(&self, dek: &Dek) -> HeaderValue {
        let token = URL_SAFE_NO_PAD.encode(crypto::random_bytes::<32>());
        self.sessions
            .write()
            .unwrap()
            .insert(token.clone(), dek.clone());
        HeaderValue::from_str(&format!(
            "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict"
        ))
        .expect("会话 Cookie 无效")
    }

    fn session_token(headers: &HeaderMap) -> Option<&str> {
        headers
            .get(header::COOKIE)?
            .to_str()
            .ok()?
            .split(';')
            .filter_map(|part| part.trim().split_once('='))
            .find_map(|(name, value)| (name == SESSION_COOKIE).then_some(value))
    }

    fn session_dek(&self, headers: &HeaderMap) -> Option<Dek> {
        let token = Self::session_token(headers)?;
        self.sessions.read().unwrap().get(token).cloned()
    }

    pub fn any_session_dek(&self) -> Option<Dek> {
        self.sessions.read().unwrap().values().next().cloned()
    }
    /// 设置页输入正确 Konami 序列后，为当前会话开启开发者模式（仅内存）。
    pub fn enable_developer(&self, headers: &HeaderMap) -> bool {
        let Some(token) = Self::session_token(headers) else {
            return false;
        };
        if !self.sessions.read().unwrap().contains_key(token) {
            return false;
        }
        self.developer_sessions.write().insert(token.to_string());
        true
    }

    pub fn is_developer(&self, headers: &HeaderMap) -> bool {
        Self::session_token(headers)
            .map(|token| self.developer_sessions.read().contains(token))
            .unwrap_or(false)
    }

    pub async fn sms_token_matches(&self, token: &str) -> Result<bool, sea_orm::DbErr> {
        let configured_hash = entity::preference::Entity::find_by_id(1)
            .one(&self.db)
            .await?
            .map(|preferences| preferences.sms_api_token_hash)
            .unwrap_or_default();
        let expected_hash = if configured_hash.is_empty() {
            self.sms_api_token_hash.as_str()
        } else {
            configured_hash.as_str()
        };
        let supplied_hash = sms_api_token_hash(token);
        Ok(constant_time_eq(
            expected_hash.as_bytes(),
            supplied_hash.as_bytes(),
        ))
    }

    pub fn remove_session(&self, headers: &HeaderMap) {
        if let Some(token) = Self::session_token(headers) {
            self.sessions.write().unwrap().remove(token);
        }
    }

    pub fn clear_sessions(&self) {
        self.sessions.write().unwrap().clear();
    }

    pub fn clear_session_cookie() -> HeaderValue {
        HeaderValue::from_static("haruka_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")
    }
}

pub(crate) fn sms_api_token_hash(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

async fn require_unlock(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    if let Some(dek) = state.session_dek(req.headers()) {
        if let Err(error) = investment_funds::ensure_default_funds(&state, &dek).await {
            return error.into_response();
        }
        req.extensions_mut().insert(SessionDek(dek));
        let privacy_access = privacy::is_unlocked(&state, req.headers()).await;
        let recheck_privacy = !matches!(
            req.uri().path(),
            "/lock" | "/privacy/lock" | "/privacy/password" | "/privacy/setup" | "/privacy/unlock"
        );
        let privacy_headers = (privacy_access && recheck_privacy).then(|| req.headers().clone());
        req.extensions_mut()
            .insert(privacy::PrivacyAccess(privacy_access));
        let mut response = next.run(req).await;
        if let Some(headers) = privacy_headers {
            if !privacy::is_unlocked(&state, &headers).await {
                response = (axum::http::StatusCode::UNAUTHORIZED, "隐私模式已锁定").into_response();
            }
        }
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
            .headers_mut()
            .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        return response;
    }

    let has_meta = match meta::Entity::find_by_id(1).one(&state.db).await {
        Ok(row) => row.is_some(),
        Err(error) => {
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("查询初始化状态失败：{error}"),
            )
                .into_response();
        }
    };
    let target = if has_meta { "/unlock" } else { "/setup" };
    Redirect::to(target).into_response()
}

/// 开发者页与工具仅在当前会话通过设置页 Konami 序列开启开发者模式后可用。
async fn require_developer(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if state.is_developer(req.headers()) {
        return next.run(req).await;
    }
    (axum::http::StatusCode::NOT_FOUND, "页面不存在").into_response()
}

async fn client_time_zone(mut req: Request, next: Next) -> Response {
    let zone = req
        .headers()
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|cookies| {
            cookies.split(';').find_map(|part| {
                let (name, value) = part.trim().split_once('=')?;
                (name == "haruka_time_zone").then_some(value)
            })
        })
        .and_then(|value| {
            if let Ok(zone) = value.parse::<chrono_tz::Tz>() {
                return Some(zone);
            }
            let mut decoded = [0u8; 128];
            let mut length = 0;
            let mut bytes = value.bytes();
            while let Some(byte) = bytes.next() {
                let byte = if byte == b'%' {
                    let high = char::from(bytes.next()?).to_digit(16)?;
                    let low = char::from(bytes.next()?).to_digit(16)?;
                    (high * 16 + low) as u8
                } else {
                    byte
                };
                *decoded.get_mut(length)? = byte;
                length += 1;
            }
            std::str::from_utf8(&decoded[..length]).ok()?.parse().ok()
        })
        .unwrap_or(chrono_tz::UTC);
    req.extensions_mut().insert(handlers::ClientTimeZone(zone));
    next.run(req).await
}

#[tokio::main]
async fn main() {
    let addr = resolve_listen_addr().unwrap_or_else(|error| {
        eprintln!("启动参数错误：{error}\n");
        print_usage();
        process::exit(2);
    });
    let db = db::init().await;
    site_footer::load(&db).await.expect("加载网站页脚配置失败");
    let passkey_origin =
        env::var("PASSKEY_ORIGIN").unwrap_or_else(|_| default_passkey_origin(&addr));
    let passkey_rp_id = env::var("PASSKEY_RP_ID").unwrap_or_else(|_| {
        Url::parse(&passkey_origin)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_else(|| "localhost".to_string())
    });
    let origin = Url::parse(&passkey_origin).expect("PASSKEY_ORIGIN 不是有效 URL");
    let webauthn = WebauthnBuilder::new(&passkey_rp_id, &origin)
        .expect("Passkey RP 配置无效")
        .rp_name("haruka")
        .build()
        .expect("Passkey 配置无效");
    let sms_api_token = env::var("SMS_API_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
        .unwrap_or_else(|| {
            crate::dev_log::warn(
                "警告：SMS_API_TOKEN 未配置，/api/sms 正在使用兼容令牌；对外部署前请设置随机长令牌",
            );
            "AppleToken".to_string()
        });
    let shutdown_db = db.clone();
    let state = AppState {
        db,
        developer_sessions: Arc::new(parking_lot::RwLock::new(std::collections::HashSet::new())),
        started_at: Instant::now(),
        listen_addr: addr.clone(),
        sessions: Arc::new(RwLock::new(HashMap::new())),
        password_attempts: Arc::new(tokio::sync::Mutex::new(
            password_attempts::Attempts::default(),
        )),
        privacy: Arc::new(tokio::sync::Mutex::new(privacy::PrivacyState::default())),
        balance_writes: Arc::new(tokio::sync::Mutex::new(())),
        fund_migration_ready: Arc::new(tokio::sync::OnceCell::new()),
        fx_client: reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(8))
            .user_agent("haruka/0.1")
            .build()
            .expect("汇率客户端初始化失败"),
        fx_fetches: Arc::new(tokio::sync::Mutex::new(())),
        market_client: reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .user_agent("haruka/0.1")
            .build()
            .expect("指数行情客户端初始化失败"),
        market_fetches: Arc::new(tokio::sync::Mutex::new(())),
        sms_api_token_hash: Arc::new(sms_api_token_hash(&sms_api_token)),
        pending_sms: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
        webauthn: Arc::new(webauthn),
        passkey_registrations: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        passkey_enrollments: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        passkey_authentications: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        passkey_repairs: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
    };
    let developer = Router::new()
        .route("/developer", get(handlers::developer::page))
        .route("/developer/metrics", get(handlers::developer::metrics))
        .route("/developer/logs", get(handlers::developer::logs))
        .route("/developer/backtrace", get(handlers::developer::backtrace))
        .route(
            "/developer/check-updates",
            post(handlers::developer::check_updates),
        )
        .route(
            "/developer/db/{table}",
            get(handlers::developer::table_view),
        )
        .route(
            "/developer/db/{table}/cell",
            post(handlers::developer::update_cell),
        )
        .route("/developer/sql", post(handlers::developer::execute_sql))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_developer,
        ));

    let protected = Router::new()
        .route("/privacy", get(privacy::show))
        .route("/privacy/setup", post(privacy::setup))
        .route("/privacy/unlock", post(privacy::unlock))
        .route("/privacy/activity", post(privacy::activity))
        .route("/privacy/lock", post(privacy::lock))
        .route("/privacy/password", post(privacy::change_password))
        .route("/privacy/bills", get(handlers::bills::private_list))
        .route("/", get(handlers::dashboard::redirect))
        .route("/dashboard", get(handlers::dashboard::show))
        .route(
            "/accounts",
            get(handlers::accounts::list).post(handlers::accounts::create),
        )
        .route("/accounts/new", get(handlers::accounts::new_form))
        .route(
            "/accounts/{id}/card-number",
            post(handlers::accounts::card_number),
        )
        .route(
            "/accounts/{id}/balance-summary",
            get(handlers::accounts::balance_summary),
        )
        .route("/accounts/{id}", get(handlers::accounts::detail))
        .route(
            "/accounts/{id}/statement",
            get(handlers::account_statements::show).post(handlers::account_statements::compare),
        )
        .route(
            "/accounts/{id}/edit",
            get(handlers::accounts::edit_form).post(handlers::accounts::update),
        )
        .route(
            "/accounts/{id}/balance",
            get(handlers::accounts::balance_form).post(handlers::accounts::force_balance),
        )
        .route("/accounts/{id}/delete", post(handlers::accounts::delete))
        .route(
            "/accounts/{id}/funds",
            get(handlers::funds::list).post(handlers::funds::create),
        )
        .route("/accounts/{id}/funds/new", get(handlers::funds::new_form))
        .route(
            "/accounts/{id}/funds/valuation",
            get(handlers::funds::valuation_form).post(handlers::funds::calibrate),
        )
        .route(
            "/funds/valuation",
            get(handlers::funds::all_valuation_form).post(handlers::funds::calibrate_all),
        )
        .route(
            "/funds/{id}/edit",
            get(handlers::funds::edit_form).post(handlers::funds::update),
        )
        .route("/funds/{id}/delete", post(handlers::funds::delete))
        .route(
            "/budgets",
            get(handlers::budgets::show).post(handlers::budgets::update),
        )
        .route(
            "/budgets/category-limits",
            post(handlers::budgets::update_category_limit),
        )
        .route(
            "/bills",
            get(handlers::bills::list).post(handlers::bills::create),
        )
        .route("/bills/batch", post(handlers::bills::create_batch))
        .route("/bills/search", get(handlers::bills::advanced_search))
        .route("/bills/export.csv", get(handlers::bills::export_csv))
        .route(
            "/bills/search/export.csv",
            get(handlers::bills::export_advanced_csv),
        )
        .route("/bills/new", get(handlers::bills::new_form))
        .route(
            "/bills/share-bundle",
            get(handlers::shares::bundle_share_form).post(handlers::shares::create_bundle),
        )
        .route(
            "/bills/{id}/share",
            get(handlers::shares::bill_share_form).post(handlers::shares::create),
        )
        .route("/aa", get(handlers::aa::list).post(handlers::aa::create))
        .route("/aa/new", get(handlers::aa::new_form))
        .route(
            "/aa/checkout",
            get(handlers::aa::checkout::form).post(handlers::aa::checkout::submit),
        )
        .route("/aa/fx-quote", get(handlers::aa::fx_quote))
        .route(
            "/aa/payment-methods",
            get(handlers::aa::payment_methods::list)
                .post(handlers::aa::payment_methods::create)
                .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route(
            "/aa/payment-methods/{id}/edit",
            get(handlers::aa::payment_methods::edit_form)
                .post(handlers::aa::payment_methods::update)
                .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route(
            "/aa/payment-methods/{id}/delete",
            post(handlers::aa::payment_methods::delete),
        )
        .route(
            "/aa/payment-methods/{id}/qr",
            get(handlers::aa::payment_methods::qr_image),
        )
        .route("/aa/{id}", get(handlers::aa::detail))
        .route("/aa/{id}/qr.svg", get(handlers::aa::share_qr_svg))
        .route(
            "/aa/{id}/edit",
            get(handlers::aa::edit_form).post(handlers::aa::update),
        )
        .route("/aa/{id}/confirm", post(handlers::aa::confirm_participant))
        .route(
            "/aa/{id}/link-existing",
            post(handlers::aa::link_existing_income),
        )
        .route("/aa/{id}/revoke-share", post(handlers::aa::revoke_share))
        .route("/aa/{id}/delete", post(handlers::aa::delete_split))
        .route("/bills/{id}", get(handlers::bills::detail))
        .route(
            "/bills/{id}/refund",
            get(handlers::refunds::new_form).post(handlers::refunds::create),
        )
        .route(
            "/bills/{id}/edit",
            get(handlers::bills::edit_form).post(handlers::bills::update),
        )
        .route("/bills/{id}/delete", post(handlers::bills::delete))
        .route(
            "/subscriptions",
            get(handlers::subscriptions::list).post(handlers::subscriptions::create),
        )
        .route(
            "/subscriptions/search",
            get(handlers::subscriptions::advanced_search),
        )
        .route("/subscriptions/new", get(handlers::subscriptions::new_form))
        .route(
            "/subscriptions/{id}/edit",
            get(handlers::subscriptions::edit_form).post(handlers::subscriptions::update),
        )
        .route(
            "/subscriptions/{id}/expense",
            post(handlers::subscriptions::create_expense),
        )
        .route(
            "/subscriptions/{id}/pause",
            post(handlers::subscriptions::pause),
        )
        .route(
            "/subscriptions/{id}/resume",
            post(handlers::subscriptions::resume),
        )
        .route(
            "/subscriptions/{id}/delete",
            post(handlers::subscriptions::delete),
        )
        .route(
            "/subscriptions/run-due",
            post(handlers::subscriptions::run_due),
        )
        .route(
            "/savings",
            get(handlers::savings::list).post(handlers::savings::create),
        )
        .route("/savings/new", get(handlers::savings::new_form))
        .route(
            "/savings/targets",
            get(handlers::savings::targets_form).post(handlers::savings::apply_targets),
        )
        .route(
            "/savings/{id}/edit",
            get(handlers::savings::edit_form).post(handlers::savings::update),
        )
        .route("/savings/deposit", post(handlers::savings::quick_deposit))
        .route("/savings/{id}/deposit", post(handlers::savings::deposit))
        .route("/savings/{id}/withdraw", post(handlers::savings::withdraw))
        .route("/savings/{id}/redeem", post(handlers::savings::redeem))
        .route("/savings/{id}/delete", post(handlers::savings::delete))
        .route("/savings/run-due", post(handlers::savings::run_due))
        .route("/finance", get(handlers::finance::show))
        .route("/finance/save", post(handlers::finance::save))
        .route("/finance/generate", post(handlers::finance::generate))
        .route(
            "/investments",
            get(handlers::investments::list).post(handlers::investments::create),
        )
        .route("/investments/new", get(handlers::investments::new_form))
        .route(
            "/investments/{id}/edit",
            get(handlers::investments::edit_form).post(handlers::investments::update),
        )
        .route(
            "/investments/{id}/toggle",
            post(handlers::investments::toggle),
        )
        .route(
            "/investments/{id}/execute-manual",
            post(handlers::investments::execute_manual),
        )
        .route(
            "/investments/{id}/delete",
            post(handlers::investments::delete),
        )
        .route("/investments/run-due", post(handlers::investments::run_due))
        .route("/sms", get(handlers::investments::sms_list))
        .route(
            "/sms/templates",
            get(handlers::sms_templates::list).post(handlers::sms_templates::create),
        )
        .route("/sms/templates/new", get(handlers::sms_templates::new_form))
        .route(
            "/sms/templates/preview",
            post(handlers::sms_templates::preview),
        )
        .route(
            "/sms/templates/{id}/edit",
            get(handlers::sms_templates::edit_form).post(handlers::sms_templates::update),
        )
        .route(
            "/sms/templates/{id}/delete",
            post(handlers::sms_templates::delete),
        )
        .route(
            "/sms/templates/{id}/toggle",
            post(handlers::sms_templates::toggle),
        )
        .route(
            "/sms/process-pending",
            post(handlers::investments::process_pending_sms),
        )
        .route(
            "/sms/{id}/confirm",
            post(handlers::investments::confirm_sms_transfer),
        )
        .route("/sms/{id}/ignore", post(handlers::investments::ignore_sms))
        .route(
            "/investments/smart-preview",
            get(handlers::investments::smart_preview),
        )
        .route(
            "/investments/calendar/closed-days",
            post(handlers::investments::create_closed_day),
        )
        .route(
            "/investments/calendar/closed-days/{date}/delete",
            post(handlers::investments::delete_closed_day),
        )
        .route("/installments", get(handlers::installments::list))
        .route(
            "/installments/search",
            get(handlers::installments::advanced_search),
        )
        .route(
            "/installments/reconcile",
            get(handlers::installment_reconcile::preview),
        )
        .route(
            "/installments/reconcile/apply",
            post(handlers::installment_reconcile::apply),
        )
        .route(
            "/installments/reconcile/decline",
            post(handlers::installment_reconcile::decline),
        )
        .route(
            "/installments/{plan_id}/items/{item_id}/amount",
            get(handlers::installments::item_amount_form)
                .post(handlers::installments::update_item_amount),
        )
        .route("/installments/{id}", get(handlers::installments::detail))
        .route(
            "/installments/{id}/delete",
            get(handlers::installments::delete_form).post(handlers::installments::delete),
        )
        .route(
            "/installments/{id}/review",
            post(handlers::installments::review),
        )
        .route(
            "/installments/{id}/cancel-conversion",
            post(handlers::repayments::cancel_conversion),
        )
        .route("/repayments", post(handlers::repayments::create))
        .route("/repayments/new", get(handlers::repayments::new_form))
        .route("/repayments/options", get(handlers::repayments::options))
        .route(
            "/installments/items/{id}/paid",
            post(handlers::installments::set_paid),
        )
        .route(
            "/transfers",
            get(handlers::dashboard::redirect).post(handlers::transfers::create),
        )
        .route("/transfers/quote", get(handlers::transfers::quote))
        .route("/transfers/topup", post(handlers::transfers::create_topup))
        .route("/metro/cities", get(handlers::metro::cities))
        .route("/metro/maps/{city_code}", get(handlers::metro::get_map))
        .route(
            "/metro/maps/{city_code}/upload",
            post(handlers::metro::upload_map)
                .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route(
            "/transfers/{id}/edit",
            get(handlers::transfers::edit_time_form).post(handlers::transfers::update_time),
        )
        .route("/transfers/{id}/delete", post(handlers::transfers::delete))
        .route(
            "/debts",
            get(|| async { axum::response::Redirect::to("/debt-requests") }),
        )
        .route("/debts/{id}/delete", post(handlers::debts::delete_record))
        .route(
            "/debt-people",
            get(handlers::debts::people).post(handlers::debts::create_person),
        )
        .route(
            "/debt-people/search",
            get(handlers::debts::advanced_people_search),
        )
        .route("/debt-people/new", get(handlers::debts::new_person_form))
        .route(
            "/debt-people/{id}/edit",
            get(handlers::debts::edit_person_form).post(handlers::debts::update_person),
        )
        .route(
            "/debt-people/{id}/delete",
            post(handlers::debts::delete_person),
        )
        .route(
            "/debt-requests",
            get(handlers::debt_requests::list).post(handlers::debt_requests::create),
        )
        .route("/debt-requests/new", get(handlers::debt_requests::new_form))
        .route("/debt-requests/lpr", get(handlers::debt_requests::lpr))
        .route(
            "/debt-requests/{id}/confirm",
            post(handlers::debt_requests::confirm),
        )
        .route(
            "/debt-requests/{id}/repayment",
            post(handlers::debt_requests::submit_repayment),
        )
        .route(
            "/debt-requests/{id}/settle",
            post(handlers::debt_requests::settle),
        )
        .route(
            "/debt-requests/{id}/revoke",
            post(handlers::debt_requests::revoke),
        )
        .route(
            "/debt-requests/{id}/delete",
            post(handlers::debt_requests::delete),
        )
        .route("/settings", get(handlers::settings::show))
        .route(
            "/settings/developer/enable",
            post(handlers::settings::enable_developer),
        )
        .route(
            "/settings/check-updates",
            post(handlers::settings::check_updates),
        )
        .route("/shares", get(handlers::shares::list))
        .route("/shares/{id}/delete", post(handlers::shares::delete))
        .route(
            "/settings/currency",
            post(handlers::settings::update_currency),
        )
        .route(
            "/settings/time-lock",
            post(handlers::settings::update_time_lock),
        )
        .route("/settings/footer", post(handlers::settings::update_footer))
        .route(
            "/settings/owner-name",
            post(handlers::settings::update_owner_name),
        )
        .route(
            "/settings/sms-token",
            post(handlers::settings::update_sms_token),
        )
        .route("/statistics", get(handlers::statistics::show))
        .route("/currency-converter", get(handlers::currencies::converter))
        .route(
            "/categories",
            get(handlers::categories::show).post(handlers::categories::create),
        )
        .route(
            "/categories/{id}/edit",
            get(handlers::categories::edit_form).post(handlers::categories::update),
        )
        .route(
            "/categories/{id}/delete",
            post(handlers::categories::delete),
        )
        .route(
            "/settings/recovery",
            post(handlers::auth::generate_recovery),
        )
        .route(
            "/settings/passkeys/register/start",
            post(handlers::passkeys::start_registration),
        )
        .route(
            "/settings/passkeys/register/finish",
            post(handlers::passkeys::finish_registration),
        )
        .route(
            "/settings/passkeys/register/complete",
            post(handlers::passkeys::complete_registration),
        )
        .route(
            "/settings/passkeys/{id}/delete",
            post(handlers::passkeys::delete),
        )
        .route(
            "/debt-links/pair/start",
            post(handlers::federation::pair_start),
        )
        .route(
            "/debt-links/pair/join",
            post(handlers::federation::pair_join),
        )
        .route(
            "/debt-links/requests/{id}/confirm",
            post(handlers::federation::confirm_request),
        )
        .route(
            "/debt-links/requests/{id}/status",
            post(handlers::federation::sync_status),
        )
        .route(
            "/debt-links/requests/{id}/remind",
            post(handlers::federation::remind),
        )
        .route(
            "/debt-links/requests/{id}/settle",
            post(handlers::federation::settle_request),
        )
        .route(
            "/debt-links/requests/{id}/reject",
            post(handlers::federation::reject_request),
        )
        .route("/lock", post(handlers::auth::lock))
        // 先合并开发者路由再统一挂解锁中间件，保证 SessionDek 注入覆盖全部路由。
        .merge(developer)
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_unlock,
        ));

    let app = Router::new()
        .route("/static/app.css", get(handlers::stylesheet))
        .route("/static/{*path}", get(handlers::browser_asset))
        .route("/service-worker.js", get(handlers::service_worker))
        .route(
            "/setup",
            get(handlers::auth::setup_form).post(handlers::auth::setup),
        )
        .route(
            "/unlock",
            get(handlers::auth::unlock_form).post(handlers::auth::unlock),
        )
        .route(
            "/recover",
            get(handlers::auth::recover_form).post(handlers::auth::recover),
        )
        .route(
            "/passkey/auth/start",
            post(handlers::passkeys::start_authentication),
        )
        .route(
            "/passkey/auth/finish",
            post(handlers::passkeys::finish_authentication),
        )
        .route(
            "/passkey/auth/repair",
            post(handlers::passkeys::repair_authentication),
        )
        .route(
            "/s/{token}",
            get(handlers::shares::open).post(handlers::shares::unlock),
        )
        .route(
            "/aa/s/{token}",
            get(handlers::aa::public::open).post(handlers::aa::public::unlock),
        )
        .route("/aa/s/{token}/claim", post(handlers::aa::public::claim))
        .route(
            "/r/{token}",
            get(handlers::debt_requests::open).post(handlers::debt_requests::submit),
        )
        .route(
            "/r/{token}/account",
            post(handlers::debt_requests::account_identifier),
        )
        .route("/r/{token}/verify", post(handlers::debt_requests::verify))
        .route("/debt-link/pair", post(handlers::federation::receive_pair))
        .route(
            "/debt-link/events",
            post(handlers::federation::receive_events),
        )
        .route(
            "/debt-link/status",
            post(handlers::federation::receive_status),
        )
        .route("/api/sms", post(handlers::investments::receive_sms))
        .merge(protected)
        .with_state(state)
        .layer(middleware::from_fn(client_time_zone))
        .layer(middleware::from_fn(handlers::render_error_response));

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|error| {
            eprintln!("无法监听 {addr}：{error}");
            process::exit(1);
        });
    dev_log::info(format!("haruka 已启动，监听地址: {addr}"));
    dev_log::info(format!(
        "Passkey 来源: {passkey_origin}（RP ID: {passkey_rp_id}）"
    ));
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("服务器运行失败");
    if let Err(error) = shutdown_db.close().await {
        dev_log::warn(format!("关闭数据库连接失败：{error}"));
    }
    dev_log::info("haruka 已优雅停止");
}

/// 容器内 haruka 通常是 PID 1，未安装处理函数时 SIGTERM/SIGINT 不会按默认动作终止进程。
async fn shutdown_signal() {
    let interrupt = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            dev_log::warn(format!("监听 SIGINT 失败：{error}"));
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                dev_log::warn(format!("监听 SIGTERM 失败：{error}"));
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = interrupt => {}
        _ = terminate => {}
    }
    dev_log::info("收到退出信号，开始优雅关闭");
}
