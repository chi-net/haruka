use askama::Template;
use axum::{
    extract::{Extension, Path, Query, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Redirect},
    Form, Json,
};
use chrono::Datelike;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use sea_orm::{
    sea_query::{Expr, OnConflict},
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, EntityTrait, IntoActiveModel,
    QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
};

use crate::{
    credit_dates::{self, BillingCutoff, BillingDayEffect, BillingSchedule},
    credit_statements::{self, Ledger},
    crypto, currency,
    entity::{
        account, account_detail, balance_adjustment, bill, debt_person, debt_record, debt_request,
        installment_item, installment_plan, savings_project, subscription, transfer,
    },
    AppState, SessionDek,
};

type HandlerResult<T> = Result<T, (StatusCode, String)>;

const DEFAULT_ACCOUNT_KIND: &str = "other";

fn err500(e: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn bad_request(msg: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, msg.to_string())
}

#[derive(Template)]
#[template(path = "accounts.html")]
struct AccountsTemplate {
    accounts: Vec<AccountRow>,
    per_page: usize,
    pagination: super::PaginationView,
}

struct AccountRow {
    id: i64,
    name: String,
    kind_label: String,
    is_investment: bool,
    credit_summary: String,
    note: String,
    balance: String,
    available_balance: String,
    reserved_balance: String,
    has_reserved: bool,
}

#[derive(Serialize)]
pub struct AccountBalanceResponse {
    ok: bool,
    account_id: i64,
    balance: String,
    balance_cents: String,
    available_balance: String,
    available_cents: String,
    reserved_balance: String,
    reserved_cents: String,
    currency: String,
    kind: String,
    can_transfer_out: bool,
    can_transfer_in: bool,
}

struct AccountLedgerRow {
    bill_id: i64,
    happened_at: String,
    record_type: String,
    subject: String,
    note: String,
    amount: String,
    money_class: String,
    detail_url: String,
}

#[derive(Template)]
#[template(path = "account_detail.html")]
struct AccountDetailTemplate {
    id: i64,
    name: String,
    raw_name: String,
    kind_label: String,
    is_investment: bool,
    currency: String,
    card_number_tail: String,
    account_username: String,
    credit_summary: String,
    credit_statement: Option<super::dashboard::CreditAccountSummary>,
    note: String,
    transfer_fee_rate: String,
    created_at: String,
    balance: String,
    available_balance: String,
    reserved_balance: String,
    show_available: bool,
    has_reserved: bool,
    month_label: String,
    time_zone: String,
    month_income: String,
    month_expense: String,
    month_net: String,
    total_income: String,
    total_expense: String,
    records: Vec<AccountLedgerRow>,
    per_page: usize,
    pagination: super::PaginationView,
}

#[derive(Template)]
#[template(path = "account_form.html")]
struct AccountFormTemplate {
    heading: String,
    action: String,
    name: String,
    account_kind: String,
    currency: String,
    currencies: &'static [currency::CurrencyOption],
    hierarchy_locked: bool,
    card_number: String,
    account_username: String,
    credit_limit: String,
    billing_day: String,
    is_edit: bool,
    billing_schedule_summary: String,
    repayment_day: String,
    billing_cutoff_mode: String,
    billing_cutoff_time: String,
    transfer_fee_rate: String,
    is_transit_card: bool,
    note: String,
}

#[derive(Template)]
#[template(path = "account_balance.html")]
struct AccountBalanceTemplate {
    heading: String,
    account_name: String,
    current_balance: String,
    action: String,
    help: String,
    confirm_message: String,
    button_label: String,
}

#[derive(Deserialize)]
pub struct AccountFormData {
    name: String,
    account_kind: String,
    currency: String,
    card_number: String,
    account_username: String,
    #[serde(default)]
    clear_card_number: bool,
    #[serde(default)]
    clear_account_username: bool,
    credit_limit: String,
    billing_day: String,
    #[serde(default = "default_billing_day_effective")]
    billing_day_effective: String,
    #[serde(default)]
    repayment_day: String,
    #[serde(default)]
    billing_cutoff_mode: String,
    #[serde(default)]
    billing_cutoff_time: String,
    #[serde(default)]
    transfer_fee_rate: String,
    #[serde(default)]
    is_transit_card: bool,
    note: String,
}

#[derive(Deserialize)]
pub struct AccountBalanceFormData {
    balance: String,
}

#[derive(Default, Deserialize)]
pub struct AccountsQuery {
    #[serde(default)]
    page: usize,
    #[serde(default)]
    per_page: usize,
}

#[derive(Default, Deserialize)]
pub struct AccountDetailQuery {
    #[serde(default)]
    page: usize,
    #[serde(default)]
    per_page: usize,
}

fn valid_account_kind(kind: &str) -> bool {
    matches!(
        kind,
        "payment"
            | "bank"
            | "stored_value"
            | "credit_card"
            | "credit_service"
            | "investment"
            | "other"
    )
}

fn default_billing_day_effective() -> String {
    "next_month".into()
}

fn billing_schedule_summary(detail: &account_detail::Model, today: chrono::NaiveDate) -> String {
    let current = credit_dates::effective_billing_day(detail, today);
    let mut summary = format!("当前账单日 {} 日", current);
    if let Some((day, effective_on)) = credit_dates::pending_billing_change(detail, today) {
        summary.push_str(&format!(
            " · 待生效账单日 {} 日（{} 起）",
            day, effective_on
        ));
    }
    summary
}

fn credit_summary(
    account_kind: &str,
    detail: &account_detail::Model,
    dek: &crypto::Dek,
    currency: &str,
    today: chrono::NaiveDate,
) -> String {
    let billing_day = credit_dates::effective_billing_day(detail, today);
    if billing_day <= 0 {
        return String::new();
    }
    let cutoff = BillingCutoff::resolve(account_kind, Some(detail))
        .map(BillingCutoff::summary_label)
        .unwrap_or_default();
    let cutoff_part = if cutoff.is_empty() {
        String::new()
    } else {
        format!(" · {cutoff}")
    };
    format!(
        "授信额 {} · {}{} · 还款日 {} 日{}",
        currency::format(crypto::decrypt_cents(dek, &detail.credit_limit), currency),
        billing_schedule_summary(detail, today),
        cutoff_part,
        if detail.repayment_day > 0 {
            detail.repayment_day
        } else {
            billing_day
        },
        if detail.repayment_day == 0 {
            "（随账单日）"
        } else {
            ""
        }
    )
}

fn account_kind_label(kind: &str) -> &'static str {
    match kind {
        "payment" => "支付账户",
        "bank" => "银行账户",
        "stored_value" => "储值卡账户",
        "credit_card" => "信用卡",
        "credit_service" => "信贷服务",
        "investment" => "投资账户",
        "investment_fund" => "投资基金",
        _ => "其他",
    }
}

async fn save_account_detail<C: ConnectionTrait>(
    db: &C,
    dek: &crypto::Dek,
    account_id: i64,
    kind: &str,
    card_number: &str,
    account_username: &str,
    credit_limit: i64,
    schedule: BillingSchedule,
    repayment_day: i32,
    cutoff: Option<BillingCutoff>,
) -> HandlerResult<()> {
    let billing_day = schedule.billing_day;
    let (card_number, account_username, credit_limit, billing_day, repayment_day) = match kind {
        "payment" => ("", account_username.trim(), 0, 0, 0),
        "bank" | "stored_value" => (card_number.trim(), "", 0, 0, 0),
        "investment" => (card_number.trim(), account_username.trim(), 0, 0, 0),
        "credit_card" => (
            card_number.trim(),
            "",
            credit_limit,
            billing_day,
            repayment_day,
        ),
        "credit_service" => (
            "",
            account_username.trim(),
            credit_limit,
            billing_day,
            repayment_day,
        ),
        _ => ("", "", 0, 0, 0),
    };
    if !matches!(kind, "credit_card" | "credit_service")
        && card_number.is_empty()
        && account_username.is_empty()
        && credit_limit == 0
    {
        account_detail::Entity::delete_by_id(account_id)
            .exec(db)
            .await
            .map_err(err500)?;
        return Ok(());
    }
    let (cutoff_mode, cutoff_time) = if matches!(kind, "credit_card" | "credit_service") {
        cutoff.unwrap_or(BillingCutoff::NextCycle).as_storage()
    } else {
        ("", String::new())
    };

    account_detail::Entity::insert(account_detail::ActiveModel {
        account_id: Set(account_id),
        card_number: Set(crypto::encrypt(dek, card_number.as_bytes())),
        account_username: Set(crypto::encrypt(dek, account_username.as_bytes())),
        credit_limit: Set(crypto::encrypt_cents(dek, credit_limit)),
        billing_day: Set(billing_day),
        pending_billing_day: Set(if matches!(kind, "credit_card" | "credit_service") {
            schedule.pending_billing_day
        } else {
            None
        }),
        billing_day_effective_on: Set(if matches!(kind, "credit_card" | "credit_service") {
            schedule.billing_day_effective_on
        } else {
            None
        }),
        repayment_day: Set(repayment_day),
        billing_cutoff_mode: Set(cutoff_mode.to_string()),
        billing_cutoff_time: Set(cutoff_time),
    })
    .on_conflict(
        OnConflict::column(account_detail::Column::AccountId)
            .update_columns([
                account_detail::Column::CardNumber,
                account_detail::Column::AccountUsername,
                account_detail::Column::CreditLimit,
                account_detail::Column::BillingDay,
                account_detail::Column::PendingBillingDay,
                account_detail::Column::BillingDayEffectiveOn,
                account_detail::Column::RepaymentDay,
                account_detail::Column::BillingCutoffMode,
                account_detail::Column::BillingCutoffTime,
            ])
            .to_owned(),
    )
    .exec(db)
    .await
    .map_err(err500)?;
    Ok(())
}

async fn transaction_balance<C: ConnectionTrait>(
    db: &C,
    dek: &crypto::Dek,
    account_id: i64,
) -> HandlerResult<i64> {
    let bills = bill::Entity::find()
        .filter(bill::Column::AccountId.eq(account_id))
        .all(db)
        .await
        .map_err(err500)?;
    let transfers = transfer::Entity::find()
        .filter(
            Condition::any()
                .add(transfer::Column::FromAccountId.eq(account_id))
                .add(transfer::Column::ToAccountId.eq(account_id)),
        )
        .all(db)
        .await
        .map_err(err500)?;
    let debt_records = debt_record::Entity::find()
        .filter(debt_record::Column::AccountId.eq(account_id))
        .all(db)
        .await
        .map_err(err500)?;
    transaction_balance_from_records(dek, account_id, &bills, &transfers, &debt_records)
}

pub(crate) fn transaction_balance_from_records(
    dek: &crypto::Dek,
    account_id: i64,
    bills: &[bill::Model],
    transfers: &[transfer::Model],
    debts: &[debt_record::Model],
) -> HandlerResult<i64> {
    let bills = bills.iter().filter(|bill| bill.account_id == account_id);
    let transfers = transfers.iter().filter(|transfer| {
        transfer.from_account_id == account_id || transfer.to_account_id == account_id
    });
    let debt_records = debts
        .iter()
        .filter(|record| record.account_id == account_id);
    let mut total = 0i64;
    for bill in bills {
        let cents = crypto::decrypt_cents(dek, &bill.amount);
        let signed = if bill.kind == "income" {
            cents
        } else {
            cents.checked_neg().ok_or_else(|| err500("余额超出范围"))?
        };
        total = total
            .checked_add(signed)
            .ok_or_else(|| err500("余额超出范围"))?;
    }
    for transfer in transfers {
        let from_cents = crypto::decrypt_cents(dek, &transfer.amount);
        let signed = if transfer.to_account_id == account_id {
            super::transfer_to_cents(dek, &transfer)
        } else {
            from_cents
                .checked_neg()
                .ok_or_else(|| err500("余额超出范围"))?
        };
        total = total
            .checked_add(signed)
            .ok_or_else(|| err500("余额超出范围"))?;
    }
    for record in debt_records {
        let cents = crypto::decrypt_cents(dek, &record.amount);
        let signed = if matches!(record.kind.as_str(), "borrow" | "repayment_received") {
            cents
        } else {
            cents.checked_neg().ok_or_else(|| err500("余额超出范围"))?
        };
        total = total
            .checked_add(signed)
            .ok_or_else(|| err500("余额超出范围"))?;
    }
    Ok(total)
}

pub(crate) async fn current_balance(
    state: &AppState,
    dek: &crypto::Dek,
    account_id: i64,
) -> HandlerResult<i64> {
    current_balance_on(&state.db, dek, account_id).await
}

pub(crate) async fn current_balance_on<C: ConnectionTrait>(
    db: &C,
    dek: &crypto::Dek,
    account_id: i64,
) -> HandlerResult<i64> {
    let account = account::Entity::find_by_id(account_id)
        .one(db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账户不存在".into()))?;
    if account.kind == "investment" {
        let children = account::Entity::find()
            .filter(account::Column::ParentId.eq(account_id))
            .all(db)
            .await
            .map_err(err500)?;
        let mut total = 0i64;
        for child in children {
            if child.kind != "investment_fund" || child.currency != account.currency {
                return Err(err500("基金分组或货币不一致"));
            }
            let value = transaction_balance(db, dek, child.id)
                .await?
                .checked_add(crypto::decrypt_cents(dek, &child.balance_offset))
                .ok_or_else(|| err500("余额超出范围"))?;
            total = total
                .checked_add(value)
                .ok_or_else(|| err500("持仓总价值超出范围"))?;
        }
        return Ok(total);
    }
    transaction_balance(db, dek, account_id)
        .await?
        .checked_add(crypto::decrypt_cents(dek, &account.balance_offset))
        .ok_or_else(|| err500("余额超出范围"))
}

pub(crate) async fn ensure_allowed_balance<C: ConnectionTrait>(
    db: &C,
    dek: &crypto::Dek,
    account_id: i64,
    balance: i64,
) -> HandlerResult<()> {
    let account = account::Entity::find_by_id(account_id)
        .one(db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("账户不存在"))?;
    crate::investment_funds::validate_money_account_on(db, &account).await?;
    if !matches!(account.kind.as_str(), "credit_card" | "credit_service") {
        if balance < 0 {
            return Err(bad_request("该账户不允许透支"));
        }
        return Ok(());
    }
    let detail = account_detail::Entity::find_by_id(account_id)
        .one(db)
        .await
        .map_err(err500)?
        .ok_or_else(|| err500("信用账户缺少授信配置"))?;
    let limit = crypto::decrypt_cents(dek, &detail.credit_limit);
    let minimum = limit
        .checked_neg()
        .ok_or_else(|| err500("授信额超出范围"))?;
    if balance < minimum {
        return Err(bad_request("操作后将超过该账户的可用授信额度"));
    }
    if account.kind == "credit_service" && balance > 0 {
        return Err(bad_request("信贷服务余额不能高于 0"));
    }
    Ok(())
}

pub(crate) async fn ensure_balance_delta(
    state: &AppState,
    dek: &crypto::Dek,
    account_id: i64,
    delta: i64,
) -> HandlerResult<()> {
    ensure_balance_delta_with(state, dek, account_id, delta, false).await
}

async fn ensure_balance_delta_with(
    state: &AppState,
    dek: &crypto::Dek,
    account_id: i64,
    delta: i64,
    allow_savings: bool,
) -> HandlerResult<()> {
    ensure_balance_delta_on_with(&state.db, dek, account_id, delta, allow_savings).await
}

pub(crate) async fn ensure_balance_delta_on<C: ConnectionTrait>(
    db: &C,
    dek: &crypto::Dek,
    account_id: i64,
    delta: i64,
) -> HandlerResult<()> {
    ensure_balance_delta_on_with(db, dek, account_id, delta, false).await
}

async fn ensure_balance_delta_on_with<C: ConnectionTrait>(
    db: &C,
    dek: &crypto::Dek,
    account_id: i64,
    delta: i64,
    allow_savings: bool,
) -> HandlerResult<()> {
    let projected = current_balance_on(db, dek, account_id)
        .await?
        .checked_add(delta)
        .ok_or_else(|| bad_request("余额超出范围"))?;
    if delta < 0 && !allow_savings {
        let reserved = super::savings::saved_amount_on(db, dek, account_id).await?;
        if reserved > 0 && projected < reserved {
            return Err(bad_request(
                "支出超过附属账户未冻结余额；已冻结的攒钱资金只能通过特殊情况转出",
            ));
        }
    }
    ensure_allowed_balance(db, dek, account_id, projected).await
}

pub async fn balance_summary(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
) -> HandlerResult<impl IntoResponse> {
    let _balance_guard = state.balance_writes.lock().await;
    let account = account::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账户不存在".into()))?;
    let balance = current_balance(&state, &dek, id).await?;
    let reserved = super::savings::saved_amount_on(&state.db, &dek, id).await?;
    let available = balance.saturating_sub(reserved);
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(AccountBalanceResponse {
            ok: true,
            account_id: id,
            balance: currency::format(balance, &account.currency),
            balance_cents: balance.to_string(),
            available_balance: currency::format(available, &account.currency),
            available_cents: available.to_string(),
            reserved_balance: currency::format(reserved, &account.currency),
            reserved_cents: reserved.to_string(),
            can_transfer_out: balance > 0
                && crate::investment_funds::is_money_account(&account)
                && account.kind != "credit_service"
                && balance > reserved,
            can_transfer_in: crate::investment_funds::is_money_account(&account)
                && !matches!(account.kind.as_str(), "credit_card" | "credit_service"),
            currency: account.currency,
            kind: account.kind,
        }),
    ))
}

fn parse_balance(value: &str) -> HandlerResult<i64> {
    let decimal = Decimal::from_str(value.trim())
        .map_err(|_| bad_request("余额格式不正确"))?
        .round_dp(2);
    (decimal * Decimal::from(100))
        .to_i64()
        .ok_or_else(|| bad_request("余额超出范围"))
}

fn parse_credit_settings(
    kind: &str,
    limit: &str,
    billing_day: &str,
    repayment_day: &str,
) -> HandlerResult<(i64, i32, i32)> {
    if kind != "credit_card" && kind != "credit_service" {
        return Ok((0, 0, 0));
    }
    let decimal = Decimal::from_str(limit.trim())
        .map_err(|_| bad_request("授信额格式不正确"))?
        .round_dp(2);
    if decimal < Decimal::ZERO {
        return Err(bad_request("授信额不能小于 0"));
    }
    let credit_limit = (decimal * Decimal::from(100))
        .to_i64()
        .ok_or_else(|| bad_request("授信额超出范围"))?;
    let billing_day: i32 = billing_day
        .trim()
        .parse()
        .map_err(|_| bad_request("账单日必须是 1 到 31"))?;
    if !(1..=31).contains(&billing_day) {
        return Err(bad_request("账单日必须是 1 到 31"));
    }
    let repayment_day = if repayment_day.trim().is_empty() {
        0
    } else {
        let parsed: i32 = repayment_day
            .trim()
            .parse()
            .map_err(|_| bad_request("还款日必须是 1 到 31，或留空跟随账单日"))?;
        if !(1..=31).contains(&parsed) {
            return Err(bad_request("还款日必须是 1 到 31，或留空跟随账单日"));
        }
        parsed
    };
    Ok((credit_limit, billing_day, repayment_day))
}

fn parse_credit_cutoff(
    kind: &str,
    mode: &str,
    cutoff_time: &str,
    existing: Option<(&str, Option<&account_detail::Model>)>,
) -> HandlerResult<Option<BillingCutoff>> {
    if !matches!(kind, "credit_card" | "credit_service") {
        return Ok(None);
    }
    if mode.trim().is_empty() {
        return match existing {
            Some((old_kind, detail)) if matches!(old_kind, "credit_card" | "credit_service") => {
                BillingCutoff::resolve(old_kind, detail)
                    .map(Some)
                    .map_err(|error| bad_request(&error))
            }
            _ => Ok(Some(BillingCutoff::NextCycle)),
        };
    }
    BillingCutoff::parse_form(mode, cutoff_time)
        .map(Some)
        .map_err(|error| bad_request(&error))
}

pub async fn list(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
    Query(query): Query<AccountsQuery>,
) -> HandlerResult<Html<String>> {
    let accounts = account::Entity::find()
        .order_by_asc(account::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let bills = bill::Entity::find().all(&state.db).await.map_err(err500)?;
    let transfers = transfer::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let debt_records = debt_record::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let details: HashMap<i64, account_detail::Model> = account_detail::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|detail| (detail.account_id, detail))
        .collect();
    let mut net: HashMap<i64, i64> = accounts
        .iter()
        .map(|account| {
            (
                account.id,
                crypto::decrypt_cents(&dek, &account.balance_offset),
            )
        })
        .collect();

    for bill in &bills {
        let cents = crypto::decrypt_cents(&dek, &bill.amount);
        let signed = if bill.kind == "income" {
            cents
        } else {
            cents.checked_neg().ok_or_else(|| err500("余额超出范围"))?
        };
        let current = net.get(&bill.account_id).copied().unwrap_or_default();
        net.insert(
            bill.account_id,
            current
                .checked_add(signed)
                .ok_or_else(|| err500("余额超出范围"))?,
        );
    }
    for transfer in transfers {
        let from_cents = crypto::decrypt_cents(&dek, &transfer.amount);
        let to_cents = super::transfer_to_cents(&dek, &transfer);
        let outgoing = from_cents
            .checked_neg()
            .ok_or_else(|| err500("余额超出范围"))?;
        for (account_id, signed) in [
            (transfer.from_account_id, outgoing),
            (transfer.to_account_id, to_cents),
        ] {
            let current = net.get(&account_id).copied().unwrap_or_default();
            net.insert(
                account_id,
                current
                    .checked_add(signed)
                    .ok_or_else(|| err500("余额超出范围"))?,
            );
        }
    }
    for record in debt_records {
        let cents = crypto::decrypt_cents(&dek, &record.amount);
        let signed = if matches!(record.kind.as_str(), "borrow" | "repayment_received") {
            cents
        } else {
            cents.checked_neg().ok_or_else(|| err500("余额超出范围"))?
        };
        let current = net.get(&record.account_id).copied().unwrap_or_default();
        net.insert(
            record.account_id,
            current
                .checked_add(signed)
                .ok_or_else(|| err500("余额超出范围"))?,
        );
    }
    crate::investment_funds::roll_up_balances(&accounts, &mut net)?;
    let savings_projects = savings_project::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let mut reserved_by_account: HashMap<i64, i64> = HashMap::new();
    for project in &savings_projects {
        let saved = super::savings::saved_amount(project, &dek);
        if saved > 0 {
            let entry = reserved_by_account.entry(project.account_id).or_default();
            *entry = entry.saturating_add(saved);
        }
    }

    let today = time_zone.today();
    let rows = accounts
        .into_iter()
        .filter(|account| account.kind != "investment_fund")
        .map(|account| {
            let detail = details.get(&account.id);
            let credit_summary = detail
                .map(|item| credit_summary(&account.kind, item, &dek, &account.currency, today))
                .unwrap_or_default();
            let total_cents = net.get(&account.id).copied().unwrap_or_default();
            let reserved_cents = reserved_by_account
                .get(&account.id)
                .copied()
                .unwrap_or_default();
            let available_balance = currency::format(
                total_cents.saturating_sub(reserved_cents),
                &account.currency,
            );
            AccountRow {
                id: account.id,
                name: super::bills::account_display_name(&dek, &account, detail),
                kind_label: if account.kind == "stored_value" && account.is_transit_card {
                    "交通卡"
                } else {
                    account_kind_label(&account.kind)
                }
                .into(),
                is_investment: account.kind == "investment",
                credit_summary,
                note: crypto::decrypt_string(&dek, &account.note),
                balance: currency::format(total_cents, &account.currency),
                available_balance,
                reserved_balance: currency::format(reserved_cents, &account.currency),
                has_reserved: reserved_cents > 0,
            }
        })
        .collect::<Vec<_>>();

    let total_records = rows.len();
    let pagination = super::pagination(total_records, query.page, query.per_page);
    let rows = rows
        .into_iter()
        .skip(pagination.start)
        .take(pagination.per_page)
        .collect();

    let html = AccountsTemplate {
        accounts: rows,
        per_page: pagination.per_page,
        pagination: super::pagination_view(
            &pagination,
            total_records,
            "/accounts",
            "个账户",
            std::iter::empty::<(String, String)>(),
        ),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn detail(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
    Path(id): Path<i64>,
    Query(query): Query<AccountDetailQuery>,
) -> HandlerResult<axum::response::Response> {
    let balance_guard = state.balance_writes.lock().await;
    let account = account::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账户不存在".into()))?;
    if account.kind == "investment" {
        return Ok(Redirect::to(&format!("/accounts/{id}/funds")).into_response());
    }
    let detail = account_detail::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?;
    let account_bills = bill::Entity::find()
        .filter(bill::Column::AccountId.eq(id))
        .order_by_desc(bill::Column::HappenedAt)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let account_transfers = transfer::Entity::find()
        .filter(
            Condition::any()
                .add(transfer::Column::FromAccountId.eq(id))
                .add(transfer::Column::ToAccountId.eq(id)),
        )
        .order_by_desc(transfer::Column::HappenedAt)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let account_debts = debt_record::Entity::find()
        .filter(debt_record::Column::AccountId.eq(id))
        .order_by_desc(debt_record::Column::HappenedAt)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let account_adjustments = balance_adjustment::Entity::find()
        .filter(balance_adjustment::Column::AccountId.eq(id))
        .order_by_desc(balance_adjustment::Column::HappenedAt)
        .all(&state.db)
        .await
        .map_err(err500)?;

    let today = time_zone.today();
    let balance = transaction_balance_from_records(
        &dek,
        account.id,
        &account_bills,
        &account_transfers,
        &account_debts,
    )?
    .checked_add(crypto::decrypt_cents(&dek, &account.balance_offset))
    .ok_or_else(|| err500("账户余额超出范围"))?;
    let reserved = super::savings::saved_amount_on(&state.db, &dek, account.id).await?;
    let show_available = matches!(
        account.kind.as_str(),
        "payment" | "bank" | "stored_value" | "other"
    );
    let available = balance.saturating_sub(reserved);
    let credit_statement = if matches!(account.kind.as_str(), "credit_card" | "credit_service") {
        let limit = detail
            .as_ref()
            .map(|item| crypto::decrypt_cents(&dek, &item.credit_limit))
            .unwrap_or_default();
        if account.kind == "credit_card" && limit == 0 {
            None
        } else {
            let plans: HashMap<i64, installment_plan::Model> = installment_plan::Entity::find()
                .filter(installment_plan::Column::AccountId.eq(id))
                .all(&state.db)
                .await
                .map_err(err500)?
                .into_iter()
                .map(|plan| (plan.id, plan))
                .collect();
            let plan_ids: Vec<i64> = plans.keys().copied().collect();
            let items = if plan_ids.is_empty() {
                Vec::new()
            } else {
                installment_item::Entity::find()
                    .filter(installment_item::Column::PlanId.is_in(plan_ids))
                    .order_by_asc(installment_item::Column::DueDate)
                    .all(&state.db)
                    .await
                    .map_err(err500)?
            };
            let statement = credit_statements::calculate(
                &account,
                detail.as_ref(),
                &Ledger {
                    bills: &account_bills,
                    transfers: &account_transfers,
                    debts: &account_debts,
                    adjustments: &account_adjustments,
                    plans: &plans,
                    items: &items,
                },
                &dek,
                time_zone,
                today,
            )
            .map_err(err500)?;
            Some(super::dashboard::build_credit_account_summary(
                crypto::decrypt_string(&dek, &account.name),
                &account,
                detail.as_ref(),
                balance,
                limit,
                statement,
                today,
            )?)
        }
    } else {
        None
    };
    drop(balance_guard);
    let all_accounts = account::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let account_currencies: HashMap<i64, String> = all_accounts
        .iter()
        .map(|item| (item.id, item.currency.clone()))
        .collect();
    let mut related_parent_ids: HashSet<i64> = account_bills
        .iter()
        .filter(|item| item.is_aa)
        .map(|item| item.id)
        .collect();
    for item in &account_bills {
        if let Some(pid) = item.aa_of_bill_id {
            related_parent_ids.insert(pid);
        }
    }
    let related_parent_vec: Vec<i64> = related_parent_ids.iter().copied().collect();
    let cross_account_parents = if related_parent_vec.is_empty() {
        Vec::new()
    } else {
        bill::Entity::find()
            .filter(bill::Column::Id.is_in(related_parent_vec.clone()))
            .filter(bill::Column::AccountId.ne(id))
            .all(&state.db)
            .await
            .map_err(err500)?
    };
    let cross_account_offset_children = if related_parent_vec.is_empty() {
        Vec::new()
    } else {
        bill::Entity::find()
            .filter(bill::Column::AaOfBillId.is_in(related_parent_vec))
            .filter(bill::Column::AccountId.ne(id))
            .all(&state.db)
            .await
            .map_err(err500)?
    };
    let cross_expense_ids: Vec<i64> = cross_account_parents
        .iter()
        .chain(cross_account_offset_children.iter())
        .filter(|item| item.kind == "expense")
        .map(|item| item.id)
        .collect();
    let cross_child_refunds = if cross_expense_ids.is_empty() {
        Vec::new()
    } else {
        bill::Entity::find()
            .filter(bill::Column::RefundOfBillId.is_in(cross_expense_ids))
            .all(&state.db)
            .await
            .map_err(err500)?
    };
    let mut cross_currencies = HashSet::new();
    for related in cross_account_parents
        .iter()
        .chain(cross_account_offset_children.iter())
    {
        if let Some(curr) = account_currencies.get(&related.account_id) {
            if curr != &account.currency {
                cross_currencies.insert(curr.clone());
            }
        }
    }
    let aa_rates = if cross_currencies.is_empty() {
        None
    } else {
        Some(
            currency::RateTable::load(&state, cross_currencies, &account.currency, today)
                .await
                .map_err(err500)?,
        )
    };
    let month_start = chrono::NaiveDate::from_ymd_opt(today.year(), today.month(), 1)
        .ok_or_else(|| err500("无法计算本月开始日期"))?;
    let mut month_income = 0i64;
    let mut month_expense = 0i64;
    let mut total_income = 0i64;
    let mut total_expense = 0i64;
    let refunds = super::refunds::RefundTotals::new(
        &dek,
        account_bills
            .iter()
            .chain(cross_account_parents.iter())
            .chain(cross_account_offset_children.iter())
            .chain(cross_child_refunds.iter()),
    );
    for item in &account_bills {
        let flow = match refunds.same_currency_effective_flow(
            item,
            &account_currencies,
            &account.currency,
        ) {
            Some(flow) => flow,
            None => {
                if let Some(ref rates) = aa_rates {
                    refunds
                        .converted_effective_flow(
                            item,
                            &account_currencies,
                            &account.currency,
                            rates,
                        )
                        .map_err(err500)?
                } else {
                    refunds.effective_flow(item)
                }
            }
        };
        let Some(flow) = flow else {
            continue;
        };
        let amount = flow.cents;
        let is_income = flow.kind == super::refunds::EffectiveKind::Income;
        let total = if is_income {
            &mut total_income
        } else {
            &mut total_expense
        };
        *total = total
            .checked_add(amount)
            .ok_or_else(|| err500("账户收支汇总金额超出范围"))?;
        let date = time_zone.date(item.happened_at);
        if date >= month_start && date <= today {
            let monthly = if is_income {
                &mut month_income
            } else {
                &mut month_expense
            };
            *monthly = monthly
                .checked_add(amount)
                .ok_or_else(|| err500("账户月度汇总金额超出范围"))?;
        }
    }
    let month_net = month_income
        .checked_sub(month_expense)
        .ok_or_else(|| err500("账户月结余超出范围"))?;

    let all_details = account_detail::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|detail| (detail.account_id, detail))
        .collect();
    let other_account_names =
        super::bills::account_display_names(&dek, &all_accounts, &all_details);
    let person_names: HashMap<i64, String> = debt_person::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|person| (person.id, crypto::decrypt_string(&dek, &person.name)))
        .collect();
    let installment_plans: HashMap<i64, i64> = installment_plan::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .filter_map(|plan| plan.bill_id.map(|bill_id| (bill_id, plan.id)))
        .collect();
    let transfer_fee_bill_ids: HashSet<i64> = account_transfers
        .iter()
        .filter_map(|item| item.fee_bill_id)
        .collect();

    let mut records = Vec::with_capacity(
        account_bills.len()
            + account_transfers.len()
            + account_debts.len()
            + account_adjustments.len(),
    );
    for item in account_bills {
        let incoming = item.kind == "income";
        let amount = crypto::decrypt_cents(&dek, &item.amount);
        records.push((
            item.happened_at,
            AccountLedgerRow {
                bill_id: if item.is_private { 0 } else { item.id },
                happened_at: item.happened_at.format("%Y-%m-%dT%H:%M").to_string(),
                record_type: if item.refund_of_bill_id.is_some() {
                    "退款".into()
                } else if !refunds.status(&dek, &item).is_empty() {
                    super::bills::expense_record_type(
                        installment_plans.contains_key(&item.id),
                        !incoming && (item.is_aa || item.aa_of_bill_id.is_some()),
                        refunds.status(&dek, &item),
                    )
                } else if incoming {
                    if item.is_aa || item.aa_of_bill_id.is_some() {
                        "收入(抵扣)".into()
                    } else {
                        "收入".into()
                    }
                } else if transfer_fee_bill_ids.contains(&item.id) {
                    "支出 · 转账手续费（自动）".into()
                } else {
                    super::bills::expense_record_type(
                        installment_plans.contains_key(&item.id),
                        item.is_aa || item.aa_of_bill_id.is_some(),
                        "",
                    )
                },
                subject: if item.is_private {
                    "隐私账单".into()
                } else {
                    crypto::decrypt_string(&dek, &item.category)
                },
                note: if item.is_private {
                    String::new()
                } else {
                    crypto::decrypt_string(&dek, &item.note)
                },
                amount: format!(
                    "{}{}",
                    if incoming { "+" } else { "-" },
                    currency::format(amount, &account.currency)
                ),
                money_class: if incoming {
                    "text-green-600"
                } else {
                    "text-red-600"
                }
                .into(),
                detail_url: if item.is_private {
                    String::new()
                } else {
                    installment_plans
                        .get(&item.id)
                        .map(|plan_id| format!("/installments/{plan_id}"))
                        .unwrap_or_default()
                },
            },
        ));
    }
    for item in account_transfers {
        let incoming = item.to_account_id == id;
        let amount = if incoming {
            super::transfer_to_cents(&dek, &item)
        } else {
            crypto::decrypt_cents(&dek, &item.amount)
        };
        let counterpart_id = if incoming {
            item.from_account_id
        } else {
            item.to_account_id
        };
        let counterpart = other_account_names
            .get(&counterpart_id)
            .cloned()
            .unwrap_or_else(|| "已删除账户".into());
        let is_topup = item.kind == "topup";
        let mut note = crypto::decrypt_string(&dek, &item.note);
        if !incoming && !is_topup {
            if !note.is_empty() {
                note.push_str(" · ");
            }
            note.push_str(&format!(
                "手续费 {}（费率 {}%）",
                currency::format(
                    crypto::decrypt_cents(&dek, &item.fee_amount),
                    &account.currency
                ),
                super::fees::format_rate(crypto::decrypt_cents(&dek, &item.fee_rate_bps)),
            ));
        }
        records.push((
            item.happened_at,
            AccountLedgerRow {
                bill_id: 0,
                happened_at: item.happened_at.format("%Y-%m-%dT%H:%M").to_string(),
                record_type: if is_topup {
                    if incoming {
                        "充值到账"
                    } else {
                        "充值支付"
                    }
                } else if incoming {
                    "转入"
                } else {
                    "转出"
                }
                .into(),
                subject: if is_topup {
                    if incoming {
                        format!("来自 {counterpart}")
                    } else {
                        format!("充值至 {counterpart}")
                    }
                } else if incoming {
                    format!("来自 {counterpart}")
                } else {
                    format!("转至 {counterpart}")
                },
                note,
                amount: format!(
                    "{}{}",
                    if incoming { "+" } else { "-" },
                    currency::format(amount, &account.currency)
                ),
                money_class: if incoming {
                    "text-green-600"
                } else {
                    "text-red-600"
                }
                .into(),
                detail_url: String::new(),
            },
        ));
    }
    let debt_request_ids = super::debts::request_ids_for_records(&state, &account_debts).await?;
    for item in account_debts {
        let incoming = matches!(item.kind.as_str(), "borrow" | "repayment_received");
        let amount = crypto::decrypt_cents(&dek, &item.amount);
        records.push((
            item.happened_at,
            AccountLedgerRow {
                bill_id: 0,
                happened_at: item.happened_at.format("%Y-%m-%dT%H:%M").to_string(),
                record_type: match item.kind.as_str() {
                    "lend" => "借出",
                    "borrow" => "借入",
                    "repayment_received" => "收回还款",
                    "repayment_paid" => "归还借款",
                    _ => "借还",
                }
                .into(),
                subject: person_names
                    .get(&item.person_id)
                    .cloned()
                    .unwrap_or_else(|| "已删除对象".into()),
                note: crypto::decrypt_string(&dek, &item.note),
                amount: format!(
                    "{}{}",
                    if incoming { "+" } else { "-" },
                    currency::format(amount, &account.currency)
                ),
                money_class: if incoming {
                    "text-green-600"
                } else {
                    "text-red-600"
                }
                .into(),
                detail_url: debt_request_ids
                    .get(&item.id)
                    .copied()
                    .flatten()
                    .map(|request_id| format!("/debt-requests#debt-request-{request_id}"))
                    .unwrap_or_default(),
            },
        ));
    }
    for item in account_adjustments {
        let from_balance = crypto::decrypt_cents(&dek, &item.from_balance);
        let to_balance = crypto::decrypt_cents(&dek, &item.to_balance);
        records.push((
            item.happened_at,
            AccountLedgerRow {
                bill_id: 0,
                happened_at: item.happened_at.format("%Y-%m-%dT%H:%M").to_string(),
                record_type: "余额调整".into(),
                subject: "强制设置余额".into(),
                note: format!(
                    "{} → {}",
                    currency::format(from_balance, &account.currency),
                    currency::format(to_balance, &account.currency)
                ),
                amount: currency::format(to_balance, &account.currency),
                money_class: "text-amber-700".into(),
                detail_url: String::new(),
            },
        ));
    }
    records.sort_by(|left, right| right.0.cmp(&left.0));
    let records = records.into_iter().map(|(_, row)| row).collect::<Vec<_>>();
    let total_records = records.len();
    let pagination = super::pagination(total_records, query.page, query.per_page);
    let records = records
        .into_iter()
        .skip(pagination.start)
        .take(pagination.per_page)
        .collect();

    let card_number = detail
        .as_ref()
        .map(|item| super::mask_card_number(&crypto::decrypt_string(&dek, &item.card_number)))
        .unwrap_or_default();
    let account_username = detail
        .as_ref()
        .map(|item| crypto::decrypt_string(&dek, &item.account_username))
        .unwrap_or_default();
    let credit_summary = detail
        .as_ref()
        .map(|item| credit_summary(&account.kind, item, &dek, &account.currency, today))
        .unwrap_or_default();
    let html = AccountDetailTemplate {
        id,
        name: other_account_names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| crypto::decrypt_string(&dek, &account.name)),
        raw_name: crypto::decrypt_string(&dek, &account.name),
        kind_label: if account.kind == "stored_value" && account.is_transit_card {
            "交通卡"
        } else {
            account_kind_label(&account.kind)
        }
        .into(),
        is_investment: account.kind == "investment_fund",
        currency: account.currency.clone(),
        card_number_tail: card_number,
        account_username,
        credit_summary,
        credit_statement,
        transfer_fee_rate: super::fees::format_rate(crypto::decrypt_cents(
            &dek,
            &account.transfer_fee_rate_bps,
        )),
        note: crypto::decrypt_string(&dek, &account.note),
        created_at: account.created_at.format("%Y-%m-%dT%H:%M").to_string(),
        balance: currency::format(balance, &account.currency),
        available_balance: currency::format(available, &account.currency),
        reserved_balance: currency::format(reserved, &account.currency),
        show_available,
        has_reserved: reserved > 0,
        month_label: format!("{} 年 {} 月", today.year(), today.month()),
        time_zone: time_zone.0.name().into(),
        month_income: currency::format(month_income, &account.currency),
        month_expense: currency::format(month_expense, &account.currency),
        month_net: currency::format(month_net, &account.currency),
        total_income: currency::format(total_income, &account.currency),
        total_expense: currency::format(total_expense, &account.currency),
        records,
        per_page: pagination.per_page,
        pagination: super::pagination_view(
            &pagination,
            total_records,
            &format!("/accounts/{id}"),
            "条流水",
            std::iter::empty::<(String, String)>(),
        ),
    }
    .render()
    .map_err(err500)?;
    Ok((
        [("cache-control", "no-store"), ("pragma", "no-cache")],
        Html(html),
    )
        .into_response())
}

pub async fn card_number(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
) -> HandlerResult<impl IntoResponse> {
    let detail = account_detail::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "这个账户没有卡号".into()))?;
    let card_number = crypto::decrypt_string(&dek, &detail.card_number);
    if card_number.is_empty() {
        return Err((StatusCode::NOT_FOUND, "这个账户没有卡号".into()));
    }
    Ok((
        [("cache-control", "no-store"), ("pragma", "no-cache")],
        Json(serde_json::json!({ "card_number": card_number })),
    ))
}

pub async fn new_form(State(state): State<AppState>) -> HandlerResult<Html<String>> {
    let html = AccountFormTemplate {
        heading: "新建账户".into(),
        action: "/accounts".into(),
        name: String::new(),
        account_kind: DEFAULT_ACCOUNT_KIND.into(),
        currency: currency::default_currency(&state).await.map_err(err500)?,
        currencies: currency::CURRENCIES,
        hierarchy_locked: false,
        card_number: String::new(),
        account_username: String::new(),
        credit_limit: String::new(),
        billing_day: String::new(),
        is_edit: false,
        billing_schedule_summary: String::new(),
        repayment_day: String::new(),
        billing_cutoff_mode: "next_cycle".into(),
        billing_cutoff_time: "17:00".into(),
        transfer_fee_rate: "0".into(),
        is_transit_card: false,
        note: String::new(),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn create(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Form(form): Form<AccountFormData>,
) -> HandlerResult<Redirect> {
    if form.name.trim().is_empty() {
        return Err(bad_request("账户名不能为空"));
    }
    if !valid_account_kind(&form.account_kind) {
        return Err(bad_request("账户类型无效"));
    }
    if !currency::valid(&form.currency) {
        return Err(bad_request("账户货币无效"));
    }
    BillingDayEffect::parse(&form.billing_day_effective)
        .ok_or_else(|| bad_request("账单日生效方式无效"))?;
    let (credit_limit, billing_day, repayment_day) = parse_credit_settings(
        &form.account_kind,
        &form.credit_limit,
        &form.billing_day,
        &form.repayment_day,
    )?;
    let cutoff = parse_credit_cutoff(
        &form.account_kind,
        &form.billing_cutoff_mode,
        &form.billing_cutoff_time,
        None,
    )?;
    let transfer_fee_rate = if form.account_kind == "investment" {
        0
    } else {
        super::fees::parse_rate(&form.transfer_fee_rate)?
    };
    let _balance_guard = state.balance_writes.lock().await;
    let transaction = state.db.begin().await.map_err(err500)?;
    let is_transit_card = form.account_kind == "stored_value" && form.is_transit_card;
    let account = account::ActiveModel {
        name: Set(crypto::encrypt(&dek, form.name.trim().as_bytes())),
        kind: Set(form.account_kind.clone()),
        currency: Set(form.currency.clone()),
        balance_offset: Set(crypto::encrypt_cents(&dek, 0)),
        transfer_fee_rate_bps: Set(crypto::encrypt_cents(&dek, transfer_fee_rate)),
        is_transit_card: Set(is_transit_card),
        note: Set(crypto::encrypt(&dek, form.note.trim().as_bytes())),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&transaction)
    .await
    .map_err(err500)?;
    if account.kind == "investment" {
        account::ActiveModel {
            name: Set(crypto::encrypt(&dek, "默认基金".as_bytes())),
            kind: Set("investment_fund".into()),
            parent_id: Set(Some(account.id)),
            currency: Set(account.currency.clone()),
            balance_offset: Set(crypto::encrypt_cents(&dek, 0)),
            transfer_fee_rate_bps: Set(crypto::encrypt_cents(&dek, 0)),
            note: Set(crypto::encrypt(&dek, b"")),
            sms_names: Set(crypto::encrypt(&dek, b"[]")),
            created_at: Set(account.created_at),
            ..Default::default()
        }
        .insert(&transaction)
        .await
        .map_err(err500)?;
    }
    save_account_detail(
        &transaction,
        &dek,
        account.id,
        &form.account_kind,
        &form.card_number,
        &form.account_username,
        credit_limit,
        BillingSchedule {
            billing_day,
            ..BillingSchedule::default()
        },
        repayment_day,
        cutoff,
    )
    .await?;
    transaction.commit().await.map_err(err500)?;
    Ok(Redirect::to("/accounts"))
}

pub async fn edit_form(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
    Path(id): Path<i64>,
) -> HandlerResult<Html<String>> {
    let account = account::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账户不存在".into()))?;
    if account.kind == "investment_fund" {
        return super::funds::edit_form(State(state), Extension(SessionDek(dek)), Path(id)).await;
    }
    let detail = account_detail::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?;
    let card_number = detail
        .as_ref()
        .map(|detail| super::mask_card_number(&crypto::decrypt_string(&dek, &detail.card_number)))
        .unwrap_or_default();
    let account_username = detail
        .as_ref()
        .map(|detail| crypto::decrypt_string(&dek, &detail.account_username))
        .unwrap_or_default();
    let credit_limit = detail
        .as_ref()
        .map(|detail| super::fmt_cents(crypto::decrypt_cents(&dek, &detail.credit_limit)))
        .unwrap_or_default();
    let today = time_zone.today();
    let billing_day = detail
        .as_ref()
        .filter(|detail| credit_dates::effective_billing_day(detail, today) > 0)
        .map(|detail| {
            credit_dates::pending_billing_change(detail, today)
                .map(|(day, _)| day)
                .unwrap_or_else(|| credit_dates::effective_billing_day(detail, today))
                .to_string()
        })
        .unwrap_or_default();
    let billing_schedule_summary = detail
        .as_ref()
        .filter(|detail| credit_dates::effective_billing_day(detail, today) > 0)
        .map(|detail| billing_schedule_summary(detail, today))
        .unwrap_or_default();
    let repayment_day = detail
        .as_ref()
        .filter(|detail| detail.repayment_day > 0)
        .map(|detail| detail.repayment_day.to_string())
        .unwrap_or_default();
    let (billing_cutoff_mode, billing_cutoff_time) =
        if matches!(account.kind.as_str(), "credit_card" | "credit_service") {
            let resolved = BillingCutoff::resolve(&account.kind, detail.as_ref())
                .unwrap_or_else(|_| BillingCutoff::legacy_default(&account.kind));
            let (mode, time) = resolved.as_storage();
            (
                mode.to_string(),
                if time.is_empty() {
                    "17:00".into()
                } else {
                    time
                },
            )
        } else {
            ("next_cycle".into(), "17:00".into())
        };
    let is_transit_card = account.kind == "stored_value" && account.is_transit_card;
    let html = AccountFormTemplate {
        heading: "编辑账户".into(),
        action: format!("/accounts/{id}/edit"),
        name: crypto::decrypt_string(&dek, &account.name),
        hierarchy_locked: account.kind == "investment",
        account_kind: account.kind,
        currency: account.currency,
        currencies: currency::CURRENCIES,
        card_number,
        account_username,
        credit_limit,
        billing_day,
        is_edit: true,
        billing_schedule_summary,
        repayment_day,
        billing_cutoff_mode,
        billing_cutoff_time,
        transfer_fee_rate: super::fees::format_rate(crypto::decrypt_cents(
            &dek,
            &account.transfer_fee_rate_bps,
        )),
        is_transit_card,
        note: crypto::decrypt_string(&dek, &account.note),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn update(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
    Path(id): Path<i64>,
    Form(form): Form<AccountFormData>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    if form.name.trim().is_empty() {
        return Err(bad_request("账户名不能为空"));
    }
    if !valid_account_kind(&form.account_kind) {
        return Err(bad_request("账户类型无效"));
    }
    if !currency::valid(&form.currency) {
        return Err(bad_request("账户货币无效"));
    }
    let billing_effect = BillingDayEffect::parse(&form.billing_day_effective)
        .ok_or_else(|| bad_request("账单日生效方式无效"))?;
    let (credit_limit, billing_day, repayment_day) = parse_credit_settings(
        &form.account_kind,
        &form.credit_limit,
        &form.billing_day,
        &form.repayment_day,
    )?;
    let transfer_fee_rate = if form.account_kind == "investment" {
        0
    } else {
        super::fees::parse_rate(&form.transfer_fee_rate)?
    };
    let account = account::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账户不存在".into()))?;
    if account.kind == "investment_fund" {
        return Err(bad_request("请使用基金编辑页；基金货币由投资分组决定"));
    }
    if account.kind == "investment" || form.account_kind == "investment" {
        if account.kind != form.account_kind {
            return Err(bad_request("投资分组不能与普通账户互相转换；请新建账户"));
        }
        if account.currency != form.currency {
            return Err(bad_request("投资分组货币不可修改；请新建对应货币分组"));
        }
    }
    if super::savings::is_savings_account_on(&state.db, id).await?
        && (account.kind != form.account_kind || account.currency != form.currency)
    {
        return Err(bad_request("攒钱账户不能修改类型或货币"));
    }
    if matches!(account.kind.as_str(), "credit_card" | "credit_service")
        && !matches!(form.account_kind.as_str(), "credit_card" | "credit_service")
    {
        let converted_plans = installment_plan::Entity::find()
            .select_only()
            .column(installment_plan::Column::Id)
            .filter(installment_plan::Column::AccountId.eq(id))
            .filter(installment_plan::Column::BillId.is_null())
            .into_tuple::<i64>()
            .all(&state.db)
            .await
            .map_err(err500)?;
        if !converted_plans.is_empty()
            && installment_item::Entity::find()
                .filter(installment_item::Column::PlanId.is_in(converted_plans))
                .filter(installment_item::Column::PaidAt.is_null())
                .one(&state.db)
                .await
                .map_err(err500)?
                .is_some()
        {
            return Err(bad_request(
                "账户仍有未还的最低还款余款分期，请先还清或撤销转换再改为普通账户",
            ));
        }
    }
    let balance = current_balance(&state, &dek, id).await?;
    if account.currency != form.currency {
        let has_activity = bill::Entity::find()
            .filter(bill::Column::AccountId.eq(id))
            .one(&state.db)
            .await
            .map_err(err500)?
            .is_some()
            || transfer::Entity::find()
                .filter(
                    Condition::any()
                        .add(transfer::Column::FromAccountId.eq(id))
                        .add(transfer::Column::ToAccountId.eq(id)),
                )
                .one(&state.db)
                .await
                .map_err(err500)?
                .is_some()
            || debt_record::Entity::find()
                .filter(debt_record::Column::AccountId.eq(id))
                .one(&state.db)
                .await
                .map_err(err500)?
                .is_some()
            || balance_adjustment::Entity::find()
                .filter(balance_adjustment::Column::AccountId.eq(id))
                .one(&state.db)
                .await
                .map_err(err500)?
                .is_some()
            || crypto::decrypt_cents(&dek, &account.balance_offset) != 0;
        if has_activity {
            return Err(bad_request(
                "已有余额或流水的账户不能修改货币；请新建对应货币账户后转账",
            ));
        }
    }
    if matches!(form.account_kind.as_str(), "credit_card" | "credit_service") {
        let minimum = credit_limit
            .checked_neg()
            .ok_or_else(|| bad_request("授信额超出范围"))?;
        if balance < minimum {
            return Err(bad_request("当前透支金额超过新的授信额"));
        }
        if form.account_kind == "credit_service" && balance > 0 {
            return Err(bad_request(
                "信贷服务余额不能高于 0；请先把正余额转出后再修改账户",
            ));
        }
    } else if balance < 0 {
        return Err(bad_request("当前余额为负，不能改为禁止透支的账户类型"));
    }
    let transaction = state.db.begin().await.map_err(err500)?;
    let existing_detail = account_detail::Entity::find_by_id(id)
        .one(&transaction)
        .await
        .map_err(err500)?;
    let card_number = if form.card_number.trim().is_empty() && !form.clear_card_number {
        existing_detail
            .as_ref()
            .map(|detail| crypto::decrypt_string(&dek, &detail.card_number))
            .unwrap_or_default()
    } else {
        form.card_number
    };
    let account_username =
        if form.account_username.trim().is_empty() && !form.clear_account_username {
            existing_detail
                .as_ref()
                .map(|detail| crypto::decrypt_string(&dek, &detail.account_username))
                .unwrap_or_default()
        } else {
            form.account_username
        };
    let cutoff = parse_credit_cutoff(
        &form.account_kind,
        &form.billing_cutoff_mode,
        &form.billing_cutoff_time,
        Some((&account.kind, existing_detail.as_ref())),
    )?;
    let schedule = if matches!(form.account_kind.as_str(), "credit_card" | "credit_service") {
        BillingSchedule::for_edit(
            existing_detail
                .as_ref()
                .filter(|_| matches!(account.kind.as_str(), "credit_card" | "credit_service")),
            billing_day,
            billing_effect,
            time_zone.today(),
        )
    } else {
        BillingSchedule::default()
    };
    let mut active = account.into_active_model();
    active.name = Set(crypto::encrypt(&dek, form.name.trim().as_bytes()));
    active.kind = Set(form.account_kind.clone());
    active.currency = Set(form.currency.clone());
    active.transfer_fee_rate_bps = Set(crypto::encrypt_cents(&dek, transfer_fee_rate));
    active.is_transit_card = Set(form.account_kind == "stored_value" && form.is_transit_card);
    active.note = Set(crypto::encrypt(&dek, form.note.trim().as_bytes()));
    active.update(&transaction).await.map_err(err500)?;
    save_account_detail(
        &transaction,
        &dek,
        id,
        &form.account_kind,
        &card_number,
        &account_username,
        credit_limit,
        schedule,
        repayment_day,
        cutoff,
    )
    .await?;
    transaction.commit().await.map_err(err500)?;
    Ok(Redirect::to("/accounts"))
}

pub async fn balance_form(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
) -> HandlerResult<axum::response::Response> {
    let account = account::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账户不存在".into()))?;
    if matches!(account.kind.as_str(), "investment" | "investment_fund") {
        let group = account.parent_id.unwrap_or(id);
        return Ok(Redirect::to(&format!("/accounts/{group}/funds/valuation")).into_response());
    }
    let detail = account_detail::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?;
    let html = AccountBalanceTemplate {
        heading: "设置账户余额".into(),
        account_name: super::bills::account_display_name(&dek, &account, detail.as_ref()),
        current_balance: currency::format(
            current_balance(&state, &dek, id).await?,
            &account.currency,
        ),
        action: format!("/accounts/{id}/balance"),
        help: "最多保留两位小数，并会新增一条不可删除的“余额调整”流水。普通账户不允许负数；信用账户不能低于负授信额。".into(),
        confirm_message: "确认强制设置该账户的余额？".into(),
        button_label: "设置余额".into(),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html).into_response())
}

pub async fn force_balance(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
    Form(form): Form<AccountBalanceFormData>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    let account = account::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账户不存在".into()))?;
    if matches!(account.kind.as_str(), "investment" | "investment_fund") {
        return Err(bad_request("请使用基金批量估值页面；不允许覆盖分组总余额"));
    }
    let target = parse_balance(&form.balance)?;
    ensure_allowed_balance(&state.db, &dek, id, target).await?;
    let previous = current_balance(&state, &dek, id).await?;
    let reserved = super::savings::saved_amount_on(&state.db, &dek, id).await?;
    if reserved > 0 && target < reserved {
        return Err(bad_request(
            "账户余额不能低于已冻结的攒钱金额；请先在攒钱页办理特殊情况转出",
        ));
    }
    let offset = target
        .checked_sub(transaction_balance(&state.db, &dek, id).await?)
        .ok_or_else(|| bad_request("余额超出范围"))?;
    let now = chrono::Utc::now().naive_utc();
    let transaction = state.db.begin().await.map_err(err500)?;
    let mut active = account.into_active_model();
    active.balance_offset = Set(crypto::encrypt_cents(&dek, offset));
    active.update(&transaction).await.map_err(err500)?;
    balance_adjustment::ActiveModel {
        account_id: Set(id),
        from_balance: Set(crypto::encrypt_cents(&dek, previous)),
        to_balance: Set(crypto::encrypt_cents(&dek, target)),
        happened_at: Set(now),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&transaction)
    .await
    .map_err(err500)?;
    transaction.commit().await.map_err(err500)?;
    Ok(Redirect::to(&format!("/accounts/{id}")))
}

pub async fn delete(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    let target = account::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账户不存在".into()))?;
    if super::savings::is_savings_account_on(&state.db, id).await? {
        return Err(bad_request("该账户是攒钱附属账户，请先清空并删除攒钱项目"));
    }
    if debt_request::Entity::find()
        .select_only()
        .column(debt_request::Column::Id)
        .filter(
            Condition::any()
                .add(debt_request::Column::AccountId.eq(id))
                .add(debt_request::Column::RepaymentAccountId.eq(id)),
        )
        .into_tuple::<i64>()
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some()
    {
        return Err(bad_request("账户已关联借还请求与证明，不能删除"));
    }
    let debt_ids = debt_record::Entity::find()
        .select_only()
        .column(debt_record::Column::Id)
        .filter(debt_record::Column::AccountId.eq(id))
        .into_tuple::<i64>()
        .all(&state.db)
        .await
        .map_err(err500)?;
    super::debts::ensure_records_unbound(&state, &debt_ids).await?;
    if target.kind == "investment_fund" {
        crate::investment_funds::ensure_unused(&state, &dek, id).await?;
        let transaction = state.db.begin().await.map_err(err500)?;
        let account_bill_ids: Vec<i64> = bill::Entity::find()
            .select_only()
            .column(bill::Column::Id)
            .filter(bill::Column::AccountId.eq(id))
            .into_tuple::<i64>()
            .all(&transaction)
            .await
            .map_err(err500)?;
        if !account_bill_ids.is_empty() {
            bill::Entity::update_many()
                .col_expr(bill::Column::AaOfBillId, Expr::value(Option::<i64>::None))
                .filter(bill::Column::AaOfBillId.is_in(account_bill_ids))
                .exec(&transaction)
                .await
                .map_err(err500)?;
        }
        account::Entity::delete_by_id(id)
            .exec(&transaction)
            .await
            .map_err(err500)?;
        transaction.commit().await.map_err(err500)?;
        return Ok(Redirect::to(&format!(
            "/accounts/{}/funds",
            target.parent_id.unwrap_or(id)
        )));
    }
    if target.kind == "investment" {
        let children = account::Entity::find()
            .filter(account::Column::ParentId.eq(id))
            .all(&state.db)
            .await
            .map_err(err500)?;
        crate::investment_funds::ensure_unused(&state, &dek, id).await?;
        for child in children {
            crate::investment_funds::ensure_unused(&state, &dek, child.id).await?;
        }
        let transaction = state.db.begin().await.map_err(err500)?;
        let account_bill_ids: Vec<i64> = bill::Entity::find()
            .select_only()
            .column(bill::Column::Id)
            .filter(bill::Column::AccountId.eq(id))
            .into_tuple::<i64>()
            .all(&transaction)
            .await
            .map_err(err500)?;
        if !account_bill_ids.is_empty() {
            bill::Entity::update_many()
                .col_expr(bill::Column::AaOfBillId, Expr::value(Option::<i64>::None))
                .filter(bill::Column::AaOfBillId.is_in(account_bill_ids))
                .exec(&transaction)
                .await
                .map_err(err500)?;
        }
        account::Entity::delete_by_id(id)
            .exec(&transaction)
            .await
            .map_err(err500)?;
        transaction.commit().await.map_err(err500)?;
        return Ok(Redirect::to("/accounts"));
    }
    let mut balance_changes: HashMap<i64, i64> = HashMap::new();
    let mut fee_bill_ids = HashSet::new();
    let minimum_payment_transfers: HashSet<i64> = installment_plan::Entity::find()
        .select_only()
        .column(installment_plan::Column::RepaymentTransferId)
        .filter(installment_plan::Column::RepaymentTransferId.is_not_null())
        .into_tuple::<i64>()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .collect();
    for transfer in transfer::Entity::find()
        .filter(
            Condition::any()
                .add(transfer::Column::FromAccountId.eq(id))
                .add(transfer::Column::ToAccountId.eq(id)),
        )
        .all(&state.db)
        .await
        .map_err(err500)?
    {
        if minimum_payment_transfers.contains(&transfer.id) {
            return Err(bad_request(
                "账户关联最低还款余款分期，不能通过删除账户撤销最低还款流水",
            ));
        }
        let from_amount = crypto::decrypt_cents(&dek, &transfer.amount);
        let to_amount = super::transfer_to_cents(&dek, &transfer);
        let (other_id, delta) = if transfer.from_account_id == id {
            (
                transfer.to_account_id,
                to_amount
                    .checked_neg()
                    .ok_or_else(|| bad_request("金额超出范围"))?,
            )
        } else {
            (transfer.from_account_id, from_amount)
        };
        if other_id != id {
            let current = balance_changes.get(&other_id).copied().unwrap_or_default();
            balance_changes.insert(
                other_id,
                current
                    .checked_add(delta)
                    .ok_or_else(|| bad_request("余额超出范围"))?,
            );
        }
        if let Some(fee_bill_id) = transfer.fee_bill_id {
            if fee_bill_ids.insert(fee_bill_id) {
                let fee_bill = bill::Entity::find_by_id(fee_bill_id)
                    .one(&state.db)
                    .await
                    .map_err(err500)?
                    .ok_or_else(|| err500("转账手续费账单不存在"))?;
                if fee_bill.account_id != transfer.from_account_id || fee_bill.kind != "expense" {
                    return Err(err500("转账手续费账单关联不一致"));
                }
                if fee_bill.account_id != id {
                    let current = balance_changes
                        .get(&fee_bill.account_id)
                        .copied()
                        .unwrap_or_default();
                    balance_changes.insert(
                        fee_bill.account_id,
                        current
                            .checked_add(crypto::decrypt_cents(&dek, &fee_bill.amount))
                            .ok_or_else(|| bad_request("余额超出范围"))?,
                    );
                }
            }
        }
    }
    for (account_id, delta) in balance_changes {
        ensure_balance_delta(&state, &dek, account_id, delta).await?;
    }
    let transaction = state.db.begin().await.map_err(err500)?;
    for item in installment_item::Entity::find()
        .filter(installment_item::Column::RepaymentAccountId.eq(id))
        .all(&transaction)
        .await
        .map_err(err500)?
    {
        let mut active = item.into_active_model();
        active.paid_at = Set(None);
        active.repayment_account_id = Set(None);
        active.principal_transfer_id = Set(None);
        active.charge_bill_id = Set(None);
        active.update(&transaction).await.map_err(err500)?;
    }
    subscription::Entity::update_many()
        .col_expr(
            subscription::Column::AutoDebitAccountId,
            Expr::value(Option::<i64>::None),
        )
        .filter(subscription::Column::AutoDebitAccountId.eq(id))
        .exec(&transaction)
        .await
        .map_err(err500)?;
    if !fee_bill_ids.is_empty() {
        bill::Entity::delete_many()
            .filter(bill::Column::Id.is_in(fee_bill_ids))
            .exec(&transaction)
            .await
            .map_err(err500)?;
    }
    let account_bill_ids: Vec<i64> = bill::Entity::find()
        .select_only()
        .column(bill::Column::Id)
        .filter(bill::Column::AccountId.eq(id))
        .into_tuple::<i64>()
        .all(&transaction)
        .await
        .map_err(err500)?;
    if !account_bill_ids.is_empty() {
        bill::Entity::update_many()
            .col_expr(bill::Column::AaOfBillId, Expr::value(Option::<i64>::None))
            .filter(bill::Column::AaOfBillId.is_in(account_bill_ids))
            .exec(&transaction)
            .await
            .map_err(err500)?;
    }
    account::Entity::delete_by_id(id)
        .exec(&transaction)
        .await
        .map_err(err500)?;
    transaction.commit().await.map_err(err500)?;
    let _ = super::aa::payment_methods::clear_deleted_account_defaults(&state, id).await;
    Ok(Redirect::to("/accounts"))
}
