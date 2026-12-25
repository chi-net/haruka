use askama::Template;
use axum::{
    extract::{Extension, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    Form, Json,
};
use chrono::NaiveDateTime;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

use crate::{
    crypto, currency,
    entity::{
        account, account_detail, bill, category, installment_item, installment_plan,
        investment_execution, investment_sms_event, transfer,
    },
    AppState, SessionDek,
};

type HandlerResult<T> = Result<T, (StatusCode, String)>;
const TIME_FMT: &str = "%Y-%m-%dT%H:%M";

fn err500(e: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn bad_request(msg: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, msg.to_string())
}

async fn validate_transfer_accounts(
    state: &AppState,
    dek: &crypto::Dek,
    from: &account::Model,
    to: &account::Model,
) -> HandlerResult<Option<i64>> {
    if matches!(to.kind.as_str(), "credit_card" | "credit_service") {
        return Err(bad_request("普通转账不支持转入信用账户，请使用还款"));
    }
    if from.kind == "credit_service" {
        return Err(bad_request("普通转账不支持信贷服务转出"));
    }
    if from.kind == "credit_card" {
        let balance = super::accounts::current_balance(state, dek, from.id).await?;
        if balance <= 0 {
            return Err(bad_request("普通转账仅支持当前余额大于 0 的信用卡转出"));
        }
        return Ok(Some(balance));
    }
    Ok(None)
}

#[derive(Deserialize)]
pub struct TransferFormData {
    from_account_id: i64,
    to_account_id: i64,
    amount: String,
    #[serde(default)]
    to_amount: String,
    #[serde(default)]
    fee_rate: String,
    #[serde(default)]
    fee_amount: String,
    note: String,
    happened_at: String,
    #[serde(default)]
    redirect_to: Option<String>,
}

#[derive(Deserialize)]
pub struct TopupFormData {
    from_account_id: i64,
    to_account_id: i64,
    amount: String,
    #[serde(default)]
    to_amount: String,
    #[serde(default)]
    note: String,
    happened_at: String,
    #[serde(default)]
    redirect_to: Option<String>,
}

#[derive(Deserialize)]
pub struct QuoteQuery {
    from_account_id: i64,
    to_account_id: i64,
    amount: String,
    happened_at: String,
}

#[derive(Serialize)]
pub struct QuoteResponse {
    from_currency: String,
    to_currency: String,
    to_amount: String,
}

#[derive(Serialize)]
pub struct TransferCreateResponse {
    ok: bool,
    message: String,
    redirect: String,
}

#[derive(Deserialize)]
pub struct DeleteFormData {
    #[serde(default)]
    redirect_to: Option<String>,
}

#[derive(Deserialize)]
pub struct TransferTimeFormData {
    happened_at: String,
}

#[derive(Template)]
#[template(path = "transfer_time_form.html")]
struct TransferTimeTemplate {
    transfer_id: i64,
    from_account: String,
    to_account: String,
    amount_display: String,
    note: String,
    happened_at: String,
    has_fee_bill: bool,
}

fn parse_amount(value: &str) -> HandlerResult<i64> {
    let decimal = Decimal::from_str(value.trim())
        .map_err(|_| bad_request("金额格式不正确"))?
        .round_dp(2);
    if decimal <= Decimal::ZERO {
        return Err(bad_request("金额必须大于 0"));
    }
    decimal
        .checked_mul(Decimal::from(100))
        .and_then(|value| value.to_i64())
        .ok_or_else(|| bad_request("金额超出范围"))
}

async fn fee_category<C: ConnectionTrait>(
    db: &C,
    dek: &crypto::Dek,
) -> HandlerResult<category::Model> {
    if let Some(category) = category::Entity::find()
        .filter(category::Column::Kind.eq("expense"))
        .all(db)
        .await
        .map_err(err500)?
        .into_iter()
        .find(|item| crypto::decrypt_string(dek, &item.name) == "转账手续费")
    {
        return Ok(category);
    }
    category::ActiveModel {
        kind: Set("expense".into()),
        name: Set(crypto::encrypt(dek, "转账手续费".as_bytes())),
        is_food: Set(false),
        count_limit: Set(String::new()),
        count_limit_period: Set("month".into()),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .map_err(err500)
}

fn accepts_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("application/json"))
}

pub async fn quote(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Query(query): Query<QuoteQuery>,
) -> HandlerResult<Json<QuoteResponse>> {
    if query.from_account_id == query.to_account_id {
        return Err(bad_request("转出和转入账户不能相同"));
    }
    let balance_guard = state.balance_writes.lock().await;
    let from_account = account::Entity::find_by_id(query.from_account_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("转出账户不存在"))?;
    let to_account = account::Entity::find_by_id(query.to_account_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("转入账户不存在"))?;
    validate_transfer_accounts(&state, &dek, &from_account, &to_account).await?;
    crate::investment_funds::validate_money_account(&state, &from_account).await?;
    crate::investment_funds::validate_money_account(&state, &to_account).await?;
    drop(balance_guard);
    let amount = parse_amount(&query.amount)?;
    NaiveDateTime::parse_from_str(query.happened_at.trim(), TIME_FMT)
        .map_err(|_| bad_request("时间格式不正确"))?;
    let to_amount = currency::convert_cents(
        &state,
        amount,
        &from_account.currency,
        &to_account.currency,
        chrono::Local::now().date_naive(),
    )
    .await
    .map_err(err500)?;
    Ok(Json(QuoteResponse {
        from_currency: from_account.currency,
        to_currency: to_account.currency,
        to_amount: super::fmt_cents(to_amount),
    }))
}

pub async fn create(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    headers: HeaderMap,
    Form(form): Form<TransferFormData>,
) -> HandlerResult<Response> {
    let _balance_guard = state.balance_writes.lock().await;
    if form.from_account_id == form.to_account_id {
        return Err(bad_request("转出和转入账户不能相同"));
    }
    let from_account = account::Entity::find_by_id(form.from_account_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("转出账户不存在"))?;
    let to_account = account::Entity::find_by_id(form.to_account_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("转入账户不存在"))?;
    let source_balance =
        validate_transfer_accounts(&state, &dek, &from_account, &to_account).await?;
    crate::investment_funds::validate_money_account(&state, &from_account).await?;
    crate::investment_funds::validate_money_account(&state, &to_account).await?;
    let amount = parse_amount(&form.amount)?;
    let (fee_rate_bps, fee_amount) = super::fees::resolve(
        amount,
        crypto::decrypt_cents(&dek, &from_account.transfer_fee_rate_bps),
        &form.fee_rate,
        &form.fee_amount,
    )?;
    let total_debit = amount
        .checked_add(fee_amount)
        .ok_or_else(|| bad_request("转账本金和手续费合计超出范围"))?;
    let happened_at = NaiveDateTime::parse_from_str(form.happened_at.trim(), TIME_FMT)
        .map_err(|_| bad_request("时间格式不正确"))?;
    super::validate_entry_time_lock(&state.db, happened_at).await?;
    let to_amount = if from_account.currency == to_account.currency {
        amount
    } else if form.to_amount.trim().is_empty() {
        currency::convert_cents(
            &state,
            amount,
            &from_account.currency,
            &to_account.currency,
            chrono::Local::now().date_naive(),
        )
        .await
        .map_err(err500)?
    } else {
        parse_amount(&form.to_amount)?
    };
    if let Some(balance) = source_balance {
        if total_debit > balance {
            return Err(bad_request(
                "信用卡现有余额不足以支付转账本金和手续费，禁止使用授信额度转账",
            ));
        }
        super::accounts::ensure_allowed_balance(
            &state.db,
            &dek,
            from_account.id,
            balance - total_debit,
        )
        .await?;
    } else {
        super::accounts::ensure_balance_delta(
            &state,
            &dek,
            form.from_account_id,
            total_debit
                .checked_neg()
                .ok_or_else(|| bad_request("金额超出范围"))?,
        )
        .await?;
    }
    super::accounts::ensure_balance_delta(&state, &dek, form.to_account_id, to_amount).await?;
    let transaction = state.db.begin().await.map_err(err500)?;
    let fee_bill_id = if fee_amount > 0 {
        let category = fee_category(&transaction, &dek).await?;
        let note_text = form.note.trim();
        let accounts = account::Entity::find()
            .all(&transaction)
            .await
            .map_err(err500)?;
        let details = account_detail::Entity::find()
            .all(&transaction)
            .await
            .map_err(err500)?
            .into_iter()
            .map(|detail| (detail.account_id, detail))
            .collect();
        let account_names = super::bills::account_display_names(&dek, &accounts, &details);
        let note = format!(
            "转账手续费 · {} → {}{}{}",
            account_names
                .get(&from_account.id)
                .map(String::as_str)
                .unwrap_or_default(),
            account_names
                .get(&to_account.id)
                .map(String::as_str)
                .unwrap_or_default(),
            if note_text.is_empty() { "" } else { " · " },
            note_text,
        );
        Some(
            bill::ActiveModel {
                account_id: Set(form.from_account_id),
                kind: Set("expense".into()),
                amount: Set(crypto::encrypt_cents(&dek, fee_amount)),
                category: Set(crypto::encrypt(&dek, "转账手续费".as_bytes())),
                category_id: Set(Some(category.id)),
                is_food: Set(category.is_food),
                note: Set(crypto::encrypt(&dek, note.as_bytes())),
                happened_at: Set(happened_at),
                created_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(&transaction)
            .await
            .map_err(err500)?
            .id,
        )
    } else {
        None
    };
    transfer::ActiveModel {
        from_account_id: Set(form.from_account_id),
        to_account_id: Set(form.to_account_id),
        amount: Set(crypto::encrypt_cents(&dek, amount)),
        to_amount: Set(crypto::encrypt_cents(&dek, to_amount)),
        fee_rate_bps: Set(crypto::encrypt_cents(&dek, fee_rate_bps)),
        fee_amount: Set(crypto::encrypt_cents(&dek, fee_amount)),
        fee_bill_id: Set(fee_bill_id),
        kind: Set("transfer".into()),
        note: Set(crypto::encrypt(&dek, form.note.trim().as_bytes())),
        happened_at: Set(happened_at),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&transaction)
    .await
    .map_err(err500)?;
    transaction.commit().await.map_err(err500)?;
    let redirect = match form.redirect_to.as_deref() {
        Some("/bills/new") => "/bills/new",
        Some("/bills") => "/bills",
        _ => "/dashboard",
    };
    if accepts_json(&headers) {
        Ok(Json(TransferCreateResponse {
            ok: true,
            message: if fee_amount > 0 {
                format!(
                    "转账已记录，手续费 {}",
                    currency::format(fee_amount, &from_account.currency)
                )
            } else {
                "转账已记录".into()
            },
            redirect: redirect.into(),
        })
        .into_response())
    } else {
        Ok(Redirect::to(redirect).into_response())
    }
}

pub async fn create_topup(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    headers: HeaderMap,
    Form(form): Form<TopupFormData>,
) -> HandlerResult<Response> {
    let _balance_guard = state.balance_writes.lock().await;
    if form.from_account_id == form.to_account_id {
        return Err(bad_request("付款账户和充值储值卡不能相同"));
    }
    let from_account = account::Entity::find_by_id(form.from_account_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("付款账户不存在"))?;
    let to_account = account::Entity::find_by_id(form.to_account_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("充值储值卡不存在"))?;
    if to_account.kind != "stored_value" {
        return Err(bad_request("充值目标必须是储值卡账户"));
    }
    crate::investment_funds::validate_money_account(&state, &from_account).await?;
    crate::investment_funds::validate_money_account(&state, &to_account).await?;
    let amount = parse_amount(&form.amount)?;
    let happened_at = NaiveDateTime::parse_from_str(form.happened_at.trim(), TIME_FMT)
        .map_err(|_| bad_request("时间格式不正确"))?;
    super::validate_occurred_at(happened_at)?;
    super::validate_entry_time_lock(&state.db, happened_at).await?;
    let to_amount = if form.to_amount.trim().is_empty() {
        if from_account.currency == to_account.currency {
            amount
        } else {
            currency::convert_cents(
                &state,
                amount,
                &from_account.currency,
                &to_account.currency,
                chrono::Local::now().date_naive(),
            )
            .await
            .map_err(err500)?
        }
    } else {
        parse_amount(&form.to_amount)?
    };
    super::accounts::ensure_balance_delta(
        &state,
        &dek,
        form.from_account_id,
        amount
            .checked_neg()
            .ok_or_else(|| bad_request("金额超出范围"))?,
    )
    .await?;
    super::accounts::ensure_balance_delta(&state, &dek, form.to_account_id, to_amount).await?;
    let transaction = state.db.begin().await.map_err(err500)?;
    transfer::ActiveModel {
        from_account_id: Set(form.from_account_id),
        to_account_id: Set(form.to_account_id),
        amount: Set(crypto::encrypt_cents(&dek, amount)),
        to_amount: Set(crypto::encrypt_cents(&dek, to_amount)),
        fee_rate_bps: Set(crypto::encrypt_cents(&dek, 0)),
        fee_amount: Set(crypto::encrypt_cents(&dek, 0)),
        fee_bill_id: Set(None),
        kind: Set("topup".into()),
        note: Set(crypto::encrypt(&dek, form.note.trim().as_bytes())),
        happened_at: Set(happened_at),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&transaction)
    .await
    .map_err(err500)?;
    transaction.commit().await.map_err(err500)?;
    let redirect = match form.redirect_to.as_deref() {
        Some("/bills/new") => "/bills/new",
        Some("/bills") => "/bills",
        _ => "/dashboard",
    };
    if accepts_json(&headers) {
        Ok(Json(TransferCreateResponse {
            ok: true,
            message: if from_account.currency == to_account.currency && amount == to_amount {
                format!(
                    "充值已记录（{}）",
                    currency::format(amount, &from_account.currency)
                )
            } else {
                format!(
                    "充值已记录（实付 {} → 到账 {}）",
                    currency::format(amount, &from_account.currency),
                    currency::format(to_amount, &to_account.currency)
                )
            },
            redirect: redirect.into(),
        })
        .into_response())
    } else {
        Ok(Redirect::to(redirect).into_response())
    }
}

pub async fn delete(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
    Form(form): Form<DeleteFormData>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    if installment_item::Entity::find()
        .filter(installment_item::Column::PrincipalTransferId.eq(id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some()
    {
        return Err(bad_request(
            "分期还款本金流水不能单独删除，请在分期详情中撤销对应还款",
        ));
    }
    if installment_plan::Entity::find()
        .filter(installment_plan::Column::RepaymentTransferId.eq(id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some()
    {
        return Err(bad_request(
            "最低还款已关联账单分期，请先撤销未使用的账单分期",
        ));
    }
    let transfer = transfer::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "转账不存在".into()))?;
    let executions = investment_execution::Entity::find()
        .filter(investment_execution::Column::TransferId.eq(id))
        .all(&state.db)
        .await
        .map_err(err500)?;
    let fee_bill_ids: BTreeSet<i64> = transfer
        .fee_bill_id
        .into_iter()
        .chain(
            executions
                .iter()
                .filter_map(|execution| execution.fee_bill_id),
        )
        .collect();
    for &fee_bill_id in &fee_bill_ids {
        super::refunds::ensure_deletable(&state, fee_bill_id).await?;
    }
    let fee_bills = bill::Entity::find()
        .filter(bill::Column::Id.is_in(fee_bill_ids.iter().copied()))
        .all(&state.db)
        .await
        .map_err(err500)?;
    // 手续费账单才实际影响余额；转账上的 fee_amount 只是快照，不能重复返还。
    let mut deltas = BTreeMap::<i64, i64>::new();
    let mut add_delta = |account_id, delta| -> HandlerResult<()> {
        let value = deltas.entry(account_id).or_default();
        *value = value
            .checked_add(delta)
            .ok_or_else(|| bad_request("金额超出范围"))?;
        Ok(())
    };
    add_delta(
        transfer.from_account_id,
        crypto::decrypt_cents(&dek, &transfer.amount),
    )?;
    add_delta(
        transfer.to_account_id,
        super::transfer_to_cents(&dek, &transfer)
            .checked_neg()
            .ok_or_else(|| bad_request("金额超出范围"))?,
    )?;
    for fee_bill in fee_bills {
        let amount = crypto::decrypt_cents(&dek, &fee_bill.amount);
        let refund = if fee_bill.kind == "income" {
            amount
                .checked_neg()
                .ok_or_else(|| bad_request("金额超出范围"))?
        } else {
            amount
        };
        add_delta(fee_bill.account_id, refund)?;
    }
    for (account_id, delta) in deltas {
        super::accounts::ensure_balance_delta(&state, &dek, account_id, delta).await?;
    }
    let transaction = state.db.begin().await.map_err(err500)?;
    // 保留短信的哈希和已处理状态，只清除失效关联；重放/补处理不能重建已撤销流水。
    investment_sms_event::Entity::update_many()
        .col_expr(
            investment_sms_event::Column::TransferId,
            sea_orm::sea_query::Expr::value(Option::<i64>::None),
        )
        .filter(investment_sms_event::Column::TransferId.eq(id))
        .exec(&transaction)
        .await
        .map_err(err500)?;
    investment_sms_event::Entity::update_many()
        .col_expr(
            investment_sms_event::Column::BillId,
            sea_orm::sea_query::Expr::value(Option::<i64>::None),
        )
        .filter(investment_sms_event::Column::BillId.is_in(fee_bill_ids.iter().copied()))
        .exec(&transaction)
        .await
        .map_err(err500)?;
    investment_execution::Entity::delete_many()
        .filter(investment_execution::Column::TransferId.eq(id))
        .exec(&transaction)
        .await
        .map_err(err500)?;
    bill::Entity::delete_many()
        .filter(bill::Column::Id.is_in(fee_bill_ids))
        .exec(&transaction)
        .await
        .map_err(err500)?;
    transfer::Entity::delete_by_id(id)
        .exec(&transaction)
        .await
        .map_err(err500)?;
    transaction.commit().await.map_err(err500)?;
    Ok(Redirect::to(
        if form.redirect_to.as_deref() == Some("/bills") {
            "/bills"
        } else {
            "/dashboard"
        },
    ))
}

pub async fn edit_time_form(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
) -> HandlerResult<Html<String>> {
    let item = transfer::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "转账记录不存在".into()))?;
    let accounts = account::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let details = account_detail::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|d| (d.account_id, d))
        .collect();
    let names = super::bills::account_display_names(&dek, &accounts, &details);
    let currencies: std::collections::HashMap<i64, String> =
        accounts.into_iter().map(|a| (a.id, a.currency)).collect();
    let default_currency = currency::default_currency(&state).await.map_err(err500)?;
    let from_currency = currencies
        .get(&item.from_account_id)
        .map(String::as_str)
        .unwrap_or(&default_currency);
    let to_currency = currencies
        .get(&item.to_account_id)
        .map(String::as_str)
        .unwrap_or(&default_currency);
    let from_cents = crypto::decrypt_cents(&dek, &item.amount);
    let to_cents = super::transfer_to_cents(&dek, &item);
    let amount_display = if from_currency == to_currency {
        currency::format(from_cents, from_currency)
    } else {
        format!(
            "{} → {}",
            currency::format(from_cents, from_currency),
            currency::format(to_cents, to_currency)
        )
    };
    let html = TransferTimeTemplate {
        transfer_id: item.id,
        from_account: names
            .get(&item.from_account_id)
            .cloned()
            .unwrap_or_else(|| "已删除账户".into()),
        to_account: names
            .get(&item.to_account_id)
            .cloned()
            .unwrap_or_else(|| "已删除账户".into()),
        amount_display,
        note: crypto::decrypt_string(&dek, &item.note),
        happened_at: item.happened_at.format(TIME_FMT).to_string(),
        has_fee_bill: item.fee_bill_id.is_some(),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn update_time(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<TransferTimeFormData>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    let new_happened_at = NaiveDateTime::parse_from_str(form.happened_at.trim(), TIME_FMT)
        .map_err(|_| bad_request("时间格式不正确"))?;
    super::validate_occurred_at(new_happened_at)?;
    let existing = transfer::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "转账记录不存在".into()))?;
    if new_happened_at != existing.happened_at {
        super::validate_entry_time_lock(&state.db, new_happened_at).await?;
    }
    let fee_bill_id = existing.fee_bill_id;
    let transaction = state.db.begin().await.map_err(err500)?;
    let mut active: transfer::ActiveModel = existing.into();
    active.happened_at = Set(new_happened_at);
    active.update(&transaction).await.map_err(err500)?;
    if let Some(fee_id) = fee_bill_id {
        if let Some(fee_bill) = bill::Entity::find_by_id(fee_id)
            .one(&transaction)
            .await
            .map_err(err500)?
        {
            let mut active_fee: bill::ActiveModel = fee_bill.into();
            active_fee.happened_at = Set(new_happened_at);
            active_fee.update(&transaction).await.map_err(err500)?;
        }
    }
    let paid_items = installment_item::Entity::find()
        .filter(installment_item::Column::PrincipalTransferId.eq(id))
        .all(&transaction)
        .await
        .map_err(err500)?;
    for paid_item in paid_items {
        let charge_bill_id = paid_item.charge_bill_id;
        let mut active_item: installment_item::ActiveModel = paid_item.into();
        active_item.paid_at = Set(Some(new_happened_at.and_utc()));
        active_item.update(&transaction).await.map_err(err500)?;
        if let Some(charge_id) = charge_bill_id {
            if let Some(charge_bill) = bill::Entity::find_by_id(charge_id)
                .one(&transaction)
                .await
                .map_err(err500)?
            {
                let mut active_charge: bill::ActiveModel = charge_bill.into();
                active_charge.happened_at = Set(new_happened_at);
                active_charge.update(&transaction).await.map_err(err500)?;
            }
        }
    }
    transaction.commit().await.map_err(err500)?;
    Ok(Redirect::to("/bills"))
}
