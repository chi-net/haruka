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
use std::{collections::HashMap, str::FromStr};

use crate::{
    crypto, currency,
    entity::{account, account_detail, bill, category, installment_plan},
    AppState, SessionDek,
};

type HandlerResult<T> = Result<T, (StatusCode, String)>;
const TIME_FMT: &str = "%Y-%m-%dT%H:%M";
const REFUND_CATEGORY: &str = "退款收入";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EffectiveKind {
    Income,
    Expense,
}

impl EffectiveKind {
    fn from_bill_kind(kind: &str) -> Option<Self> {
        match kind {
            "income" => Some(Self::Income),
            "expense" => Some(Self::Expense),
            _ => None,
        }
    }

    fn opposite(self) -> Self {
        match self {
            Self::Income => Self::Expense,
            Self::Expense => Self::Income,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EffectiveFlow {
    pub(crate) kind: EffectiveKind,
    pub(crate) cents: i64,
}

struct BillNode {
    account_id: i64,
    raw_cents: i64,
}

/// Refunds and offset children remain real cash flows, while statistics net each group into its real direction.
pub(crate) struct RefundTotals {
    nodes: HashMap<i64, BillNode>,
    refunded: HashMap<i64, i64>,
    offset_children: HashMap<i64, Vec<i64>>,
}

impl RefundTotals {
    pub(crate) fn new<'a>(
        dek: &crypto::Dek,
        bills: impl IntoIterator<Item = &'a bill::Model>,
    ) -> Self {
        let mut nodes = HashMap::new();
        let mut refunded = HashMap::new();
        let mut offset_children: HashMap<i64, Vec<i64>> = HashMap::new();
        for item in bills {
            let cents = crypto::decrypt_cents(dek, &item.amount);
            if EffectiveKind::from_bill_kind(&item.kind).is_some() {
                nodes.insert(
                    item.id,
                    BillNode {
                        account_id: item.account_id,
                        raw_cents: cents,
                    },
                );
            }
            if let Some(original) = item.refund_of_bill_id {
                let total = refunded.entry(original).or_insert(0_i64);
                *total = total.saturating_add(cents);
            } else if let Some(parent) = item.aa_of_bill_id {
                if matches!(item.kind.as_str(), "income" | "expense") {
                    offset_children.entry(parent).or_default().push(item.id);
                }
            }
        }
        Self {
            nodes,
            refunded,
            offset_children,
        }
    }

    fn effective_raw_cents(&self, bill_id: i64) -> i64 {
        let raw = self.nodes.get(&bill_id).map(|n| n.raw_cents).unwrap_or(0);
        let refunded = self.refunded.get(&bill_id).copied().unwrap_or(0);
        raw.saturating_sub(refunded).max(0)
    }

    fn parent_native_signed_net(&self, parent_id: i64) -> i64 {
        let child_total = self
            .offset_children
            .get(&parent_id)
            .map(|ids| {
                ids.iter().fold(0_i64, |acc, &cid| {
                    acc.saturating_add(self.effective_raw_cents(cid))
                })
            })
            .unwrap_or(0);
        self.effective_raw_cents(parent_id)
            .saturating_sub(child_total)
    }

    fn parent_same_currency_signed_net(
        &self,
        parent_id: i64,
        account_currencies: &HashMap<i64, String>,
        default_currency: &str,
    ) -> Option<i64> {
        let parent = self.nodes.get(&parent_id)?;
        let parent_currency = account_currencies
            .get(&parent.account_id)
            .map(String::as_str)
            .unwrap_or(default_currency);
        let mut child_total = 0_i64;
        if let Some(children) = self.offset_children.get(&parent_id) {
            for &child_id in children {
                let child = self.nodes.get(&child_id)?;
                let child_currency = account_currencies
                    .get(&child.account_id)
                    .map(String::as_str)
                    .unwrap_or(default_currency);
                if child_currency != parent_currency {
                    return None;
                }
                child_total = child_total.saturating_add(self.effective_raw_cents(child_id));
            }
        }
        Some(
            self.effective_raw_cents(parent_id)
                .saturating_sub(child_total),
        )
    }

    fn parent_converted_signed_net(
        &self,
        parent_id: i64,
        account_currencies: &HashMap<i64, String>,
        default_currency: &str,
        rates: &currency::RateTable,
    ) -> Result<i64, String> {
        let Some(parent) = self.nodes.get(&parent_id) else {
            return Ok(0);
        };
        let parent_currency = account_currencies
            .get(&parent.account_id)
            .map(String::as_str)
            .unwrap_or(default_currency);
        let mut same_currency_children = 0_i64;
        let mut cross_currency_children_default = 0_i64;
        if let Some(children) = self.offset_children.get(&parent_id) {
            for &child_id in children {
                let Some(child) = self.nodes.get(&child_id) else {
                    continue;
                };
                let eff = self.effective_raw_cents(child_id);
                let child_currency = account_currencies
                    .get(&child.account_id)
                    .map(String::as_str)
                    .unwrap_or(default_currency);
                if child_currency == parent_currency {
                    same_currency_children = same_currency_children.saturating_add(eff);
                } else {
                    let converted = rates.convert(eff, child_currency)?;
                    cross_currency_children_default =
                        cross_currency_children_default.saturating_add(converted);
                }
            }
        }
        let native_signed = self
            .effective_raw_cents(parent_id)
            .saturating_sub(same_currency_children);
        let converted_native = rates.convert(native_signed, parent_currency)?;
        Ok(converted_native.saturating_sub(cross_currency_children_default))
    }

    fn resolve_parent_flow(
        &self,
        parent_id: i64,
        parent_kind: EffectiveKind,
        signed: i64,
    ) -> Option<EffectiveFlow> {
        if signed > 0 {
            Some(EffectiveFlow {
                kind: parent_kind,
                cents: signed,
            })
        } else if signed < 0 {
            let child_count = self
                .offset_children
                .get(&parent_id)
                .map(Vec::len)
                .unwrap_or(0);
            if child_count == 1 {
                // 1 对 1 方向翻转时，净结果自动归属到金额更大的唯一子账单。
                None
            } else {
                Some(EffectiveFlow {
                    kind: parent_kind.opposite(),
                    cents: -signed,
                })
            }
        } else {
            None
        }
    }

    pub(crate) fn has_offset_children(&self, bill_id: i64) -> bool {
        self.offset_children.contains_key(&bill_id)
    }

    pub(crate) fn has_any_offsets(&self, bill_id: i64) -> bool {
        self.refunded.contains_key(&bill_id) || self.offset_children.contains_key(&bill_id)
    }

    pub(crate) fn is_offset_or_refund_participant(&self, item: &bill::Model) -> bool {
        item.refund_of_bill_id.is_some()
            || item.aa_of_bill_id.is_some()
            || self.has_any_offsets(item.id)
    }

    pub(crate) fn effective_flow(&self, item: &bill::Model) -> Option<EffectiveFlow> {
        if item.refund_of_bill_id.is_some() {
            return None;
        }
        let item_kind = EffectiveKind::from_bill_kind(&item.kind)?;
        if let Some(parent_id) = item.aa_of_bill_id {
            let is_one_to_one = self
                .offset_children
                .get(&parent_id)
                .is_some_and(|children| children.len() == 1)
                && self.nodes.contains_key(&parent_id);
            if !is_one_to_one {
                return None;
            }
            let parent_signed = self.parent_native_signed_net(parent_id);
            if parent_signed < 0 {
                Some(EffectiveFlow {
                    kind: item_kind,
                    cents: -parent_signed,
                })
            } else {
                None
            }
        } else {
            let signed = self.parent_native_signed_net(item.id);
            self.resolve_parent_flow(item.id, item_kind, signed)
        }
    }

    /// Returns `Some(flow)` if all bills in this bill's group share one currency; `None` if cross-currency.
    pub(crate) fn same_currency_effective_flow(
        &self,
        item: &bill::Model,
        account_currencies: &HashMap<i64, String>,
        default_currency: &str,
    ) -> Option<Option<EffectiveFlow>> {
        if item.refund_of_bill_id.is_some() {
            return Some(None);
        }
        let Some(item_kind) = EffectiveKind::from_bill_kind(&item.kind) else {
            return Some(None);
        };
        if let Some(parent_id) = item.aa_of_bill_id {
            let is_one_to_one = self
                .offset_children
                .get(&parent_id)
                .is_some_and(|children| children.len() == 1)
                && self.nodes.contains_key(&parent_id);
            if !is_one_to_one {
                return Some(None);
            }
            let parent_signed = self.parent_same_currency_signed_net(
                parent_id,
                account_currencies,
                default_currency,
            )?;
            if parent_signed < 0 {
                Some(Some(EffectiveFlow {
                    kind: item_kind,
                    cents: -parent_signed,
                }))
            } else {
                Some(None)
            }
        } else {
            let signed = self.parent_same_currency_signed_net(
                item.id,
                account_currencies,
                default_currency,
            )?;
            Some(self.resolve_parent_flow(item.id, item_kind, signed))
        }
    }

    pub(crate) fn converted_effective_flow(
        &self,
        item: &bill::Model,
        account_currencies: &HashMap<i64, String>,
        default_currency: &str,
        rates: &currency::RateTable,
    ) -> Result<Option<EffectiveFlow>, String> {
        if item.refund_of_bill_id.is_some() {
            return Ok(None);
        }
        let Some(item_kind) = EffectiveKind::from_bill_kind(&item.kind) else {
            return Ok(None);
        };
        if let Some(parent_id) = item.aa_of_bill_id {
            let is_one_to_one = self
                .offset_children
                .get(&parent_id)
                .is_some_and(|children| children.len() == 1)
                && self.nodes.contains_key(&parent_id);
            if !is_one_to_one {
                return Ok(None);
            }
            let parent_signed = self.parent_converted_signed_net(
                parent_id,
                account_currencies,
                default_currency,
                rates,
            )?;
            if parent_signed < 0 {
                Ok(Some(EffectiveFlow {
                    kind: item_kind,
                    cents: -parent_signed,
                }))
            } else {
                Ok(None)
            }
        } else {
            let signed = self.parent_converted_signed_net(
                item.id,
                account_currencies,
                default_currency,
                rates,
            )?;
            Ok(self.resolve_parent_flow(item.id, item_kind, signed))
        }
    }

    pub(crate) fn same_currency_net(
        &self,
        _dek: &crypto::Dek,
        item: &bill::Model,
        account_currencies: &HashMap<i64, String>,
        default_currency: &str,
    ) -> Option<i64> {
        self.parent_same_currency_signed_net(item.id, account_currencies, default_currency)
            .map(|net| net.max(0))
    }

    pub(crate) fn status(&self, dek: &crypto::Dek, item: &bill::Model) -> &'static str {
        if let Some(&refunded) = self.refunded.get(&item.id) {
            let amount = crypto::decrypt_cents(dek, &item.amount);
            if amount.saturating_sub(refunded) <= 0 {
                "已退款"
            } else {
                "部分退款"
            }
        } else {
            ""
        }
    }
}

fn err500(error: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

fn bad_request(message: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, message.into())
}

#[derive(Default, Deserialize)]
pub struct RefundQuery {
    #[serde(default)]
    redirect_to: Option<String>,
}

#[derive(Deserialize)]
pub struct RefundFormData {
    mode: String,
    #[serde(default)]
    amount: String,
    happened_at: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    redirect_to: Option<String>,
}

#[derive(Serialize)]
struct RefundResponse {
    ok: bool,
    message: String,
    redirect: String,
}

#[derive(Template)]
#[template(path = "bill_refund.html")]
struct RefundTemplate {
    id: i64,
    account_name: String,
    currency: String,
    original_category: String,
    original_note: String,
    original_happened_at: String,
    original_amount: String,
    refunded_amount: String,
    remaining_amount: String,
    happened_at: String,
    is_private: bool,
    has_installment: bool,
    can_refund: bool,
    redirect_to: String,
}

fn ledger_redirect(value: Option<&str>, is_private: bool) -> &'static str {
    if is_private {
        return "/privacy/bills";
    }
    match value {
        Some("/dashboard") => "/dashboard",
        Some("/bills/new") => "/bills/new",
        _ => "/bills",
    }
}

fn positive_cents(dek: &crypto::Dek, encrypted: &str) -> HandlerResult<i64> {
    let amount = crypto::decrypt_string(dek, encrypted)
        .parse::<i64>()
        .map_err(|_| err500("账单金额无效"))?;
    if amount <= 0 {
        return Err(err500("账单金额必须大于 0"));
    }
    Ok(amount)
}

fn parse_partial_amount(value: &str) -> HandlerResult<i64> {
    let decimal = Decimal::from_str(value.trim()).map_err(|_| bad_request("金额格式不正确"))?;
    if decimal <= Decimal::ZERO {
        return Err(bad_request("退款金额必须大于 0"));
    }
    let cents = decimal
        .checked_mul(Decimal::from(100))
        .ok_or_else(|| bad_request("退款金额超出范围"))?;
    if !cents.fract().is_zero() {
        return Err(bad_request("退款金额最多保留两位小数"));
    }
    cents
        .to_i64()
        .ok_or_else(|| bad_request("退款金额超出范围"))
}

fn ensure_refundable(original: &bill::Model) -> HandlerResult<()> {
    if original.kind != "expense" || original.refund_of_bill_id.is_some() {
        return Err(bad_request("只有原始支出账单可以退款"));
    }
    Ok(())
}

pub(crate) async fn refund_totals<C: ConnectionTrait>(
    db: &C,
    dek: &crypto::Dek,
    original: &bill::Model,
) -> HandlerResult<(i64, i64, i64)> {
    let amount = positive_cents(dek, &original.amount)?;
    let mut refunded = 0_i64;
    for refund in bill::Entity::find()
        .filter(bill::Column::RefundOfBillId.eq(original.id))
        .all(db)
        .await
        .map_err(err500)?
    {
        refunded = refunded
            .checked_add(positive_cents(dek, &refund.amount)?)
            .ok_or_else(|| err500("已退金额超出范围"))?;
    }
    let remaining = amount
        .checked_sub(refunded)
        .filter(|value| *value >= 0)
        .ok_or_else(|| err500("已退金额超过原始支出"))?;
    Ok((amount, refunded, remaining))
}

async fn has_refunds(state: &AppState, id: i64) -> HandlerResult<bool> {
    Ok(bill::Entity::find()
        .filter(bill::Column::RefundOfBillId.eq(id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some())
}

pub(crate) async fn is_partially_refunded(
    state: &AppState,
    dek: &crypto::Dek,
    bill: &bill::Model,
) -> HandlerResult<bool> {
    if bill.kind != "expense" || bill.refund_of_bill_id.is_some() {
        return Ok(false);
    }
    let (_, refunded, remaining) = refund_totals(&state.db, dek, bill).await?;
    Ok(refunded > 0 && remaining > 0)
}

pub(crate) async fn is_fully_refunded_on<C: ConnectionTrait>(
    db: &C,
    dek: &crypto::Dek,
    bill: &bill::Model,
) -> HandlerResult<bool> {
    if bill.kind != "expense" || bill.refund_of_bill_id.is_some() {
        return Ok(false);
    }
    let (_, refunded, remaining) = refund_totals(db, dek, bill).await?;
    Ok(refunded > 0 && remaining == 0)
}

pub(crate) async fn ensure_editable(state: &AppState, bill: &bill::Model) -> HandlerResult<()> {
    if bill.refund_of_bill_id.is_some() {
        return Err(bad_request("退款收入不能编辑；如需更正，请删除后重新退款"));
    }
    if has_refunds(state, bill.id).await? {
        return Err(bad_request(
            "已有退款的原账单不能编辑，请先删除全部退款记录",
        ));
    }
    Ok(())
}

pub(crate) async fn ensure_deletable(state: &AppState, id: i64) -> HandlerResult<()> {
    if has_refunds(state, id).await? {
        return Err(bad_request(
            "已有退款的原账单不能删除，请先删除全部退款记录",
        ));
    }
    Ok(())
}

async fn refund_category<C: ConnectionTrait>(db: &C, dek: &crypto::Dek) -> HandlerResult<i64> {
    if let Some(category) = category::Entity::find()
        .filter(category::Column::Kind.eq("income"))
        .all(db)
        .await
        .map_err(err500)?
        .into_iter()
        .find(|item| crypto::decrypt_string(dek, &item.name) == REFUND_CATEGORY)
    {
        return Ok(category.id);
    }
    Ok(category::ActiveModel {
        kind: Set("income".into()),
        name: Set(crypto::encrypt(dek, REFUND_CATEGORY.as_bytes())),
        is_food: Set(false),
        count_limit: Set(String::new()),
        count_limit_period: Set("month".into()),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .map_err(err500)?
    .id)
}

/// Record a real refund inside the caller's financial transaction.
pub(crate) async fn record_refund_on(
    tx: &sea_orm::DatabaseTransaction,
    dek: &crypto::Dek,
    original: &bill::Model,
    unlocked: bool,
    amount: i64,
    happened_at: NaiveDateTime,
    note: &str,
) -> HandlerResult<bill::Model> {
    super::bills::require_bill_access(original, unlocked)?;
    ensure_refundable(original)?;
    let (_, _, remaining) = refund_totals(tx, dek, original).await?;
    if amount <= 0 || amount > remaining {
        return Err(bad_request("退款金额必须大于 0 且不能超过剩余可退金额"));
    }
    super::accounts::ensure_balance_delta_on(tx, dek, original.account_id, amount).await?;
    let category_id = refund_category(tx, dek).await?;
    let inserted = bill::ActiveModel {
        account_id: Set(original.account_id),
        kind: Set("income".into()),
        amount: Set(crypto::encrypt_cents(dek, amount)),
        category: Set(crypto::encrypt(dek, REFUND_CATEGORY.as_bytes())),
        category_id: Set(Some(category_id)),
        is_food: Set(false),
        is_private: Set(original.is_private),
        refund_of_bill_id: Set(Some(original.id)),
        note: Set(crypto::encrypt(dek, note.trim().as_bytes())),
        happened_at: Set(happened_at),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(tx)
    .await
    .map_err(err500)?;
    // 全额退款后该支出不再允许作为收入的抵扣子账单，自动解除其挂钩。
    if amount == remaining && original.aa_of_bill_id.is_some() {
        let mut active: bill::ActiveModel = original.clone().into();
        active.aa_of_bill_id = Set(None);
        active.update(tx).await.map_err(err500)?;
    }
    Ok(inserted)
}

pub async fn new_form(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(crate::privacy::PrivacyAccess(unlocked)): Extension<crate::privacy::PrivacyAccess>,
    Path(id): Path<i64>,
    Query(query): Query<RefundQuery>,
) -> HandlerResult<Html<String>> {
    let original = bill::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账单不存在".into()))?;
    super::bills::require_bill_access(&original, unlocked)?;
    ensure_refundable(&original)?;
    let account = account::Entity::find_by_id(original.account_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("原账户不存在"))?;
    let details = account_detail::Entity::find_by_id(account.id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .map(|detail| (detail.account_id, detail))
        .into_iter()
        .collect::<HashMap<_, _>>();
    let names = super::bills::account_display_names(&dek, std::slice::from_ref(&account), &details);
    let (amount, refunded, remaining) = refund_totals(&state.db, &dek, &original).await?;
    let html = RefundTemplate {
        id,
        account_name: names.get(&account.id).cloned().unwrap_or_default(),
        currency: account.currency.clone(),
        original_category: crypto::decrypt_string(&dek, &original.category),
        original_note: crypto::decrypt_string(&dek, &original.note),
        original_happened_at: original.happened_at.format(TIME_FMT).to_string(),
        original_amount: currency::format(amount, &account.currency),
        refunded_amount: currency::format(refunded, &account.currency),
        remaining_amount: currency::format(remaining, &account.currency),
        happened_at: chrono::Utc::now().format(TIME_FMT).to_string(),
        is_private: original.is_private,
        has_installment: installment_plan::Entity::find()
            .filter(installment_plan::Column::BillId.eq(id))
            .filter(installment_plan::Column::DeletedAt.is_null())
            .one(&state.db)
            .await
            .map_err(err500)?
            .is_some(),
        can_refund: remaining > 0,
        redirect_to: ledger_redirect(query.redirect_to.as_deref(), original.is_private).into(),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn create(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(crate::privacy::PrivacyAccess(unlocked)): Extension<crate::privacy::PrivacyAccess>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(form): Form<RefundFormData>,
) -> HandlerResult<Response> {
    let _balance_guard = state.balance_writes.lock().await;
    let transaction = state.db.begin().await.map_err(err500)?;
    let original = bill::Entity::find_by_id(id)
        .one(&transaction)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账单不存在".into()))?;
    super::bills::require_bill_access(&original, unlocked)?;
    ensure_refundable(&original)?;
    let (_, _, remaining) = refund_totals(&transaction, &dek, &original).await?;
    if remaining == 0 {
        return Err(bad_request("该账单已全额退款"));
    }
    let amount = match form.mode.as_str() {
        "full" => remaining,
        "partial" => parse_partial_amount(&form.amount)?,
        _ => return Err(bad_request("请选择全额退款或部分退款")),
    };
    if amount > remaining {
        return Err(bad_request("退款金额不能超过剩余可退金额"));
    }
    let happened_at = NaiveDateTime::parse_from_str(form.happened_at.trim(), TIME_FMT)
        .map_err(|_| bad_request("时间格式不正确"))?;
    super::validate_entry_time_lock(&transaction, happened_at).await?;
    record_refund_on(
        &transaction,
        &dek,
        &original,
        unlocked,
        amount,
        happened_at,
        &form.note,
    )
    .await?;
    transaction.commit().await.map_err(err500)?;
    let redirect = ledger_redirect(form.redirect_to.as_deref(), original.is_private);
    if headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("application/json"))
    {
        Ok(Json(RefundResponse {
            ok: true,
            message: "退款已记录并冲减原支出，原资金记录保留".into(),
            redirect: redirect.into(),
        })
        .into_response())
    } else {
        Ok(Redirect::to(redirect).into_response())
    }
}
