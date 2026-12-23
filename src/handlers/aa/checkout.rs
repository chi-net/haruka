use askama::Template;
use axum::{
    extract::{Extension, State},
    http::StatusCode,
    response::{Html, Redirect},
    Form,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{Duration, NaiveDateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::{
    crypto, currency,
    entity::{aa_split, aa_split_participant, account, account_detail, bill, category},
    AppState, SessionDek,
};

use super::{
    bad_request, build_public_snapshots, checkbox_enabled, compute_split, err500,
    format_source_bill_ids, generate_access_code, load_importable_expenses, parse_expires_at,
    payment_methods, selected_public_payment_methods, token_hash, AaItemPayload,
    AaParticipantPayload, AaSplitPayload, EditorPaymentMethodOption, TIME_FMT,
};

type HandlerResult<T> = Result<T, (StatusCode, String)>;

#[derive(Clone, Serialize)]
struct CheckoutAccountOption {
    id: i64,
    name: String,
    currency: String,
}

#[derive(Clone)]
struct CheckoutCategoryOption {
    id: i64,
    name: String,
}

#[derive(Template)]
#[template(path = "aa_checkout.html")]
struct AaCheckoutTemplate {
    currencies: &'static [currency::CurrencyOption],
    initial_payload_json: String,
    payment_methods_json: String,
    accounts: Vec<CheckoutAccountOption>,
    expense_categories: Vec<CheckoutCategoryOption>,
    default_category_id: i64,
    recent_expenses_json: String,
    default_happened_at: String,
    default_expires_at: String,
}

#[derive(Deserialize)]
pub struct CheckoutSubmitForm {
    payload_json: String,
    #[serde(default)]
    share_enabled: String,
    #[serde(default)]
    expires_at: String,
    /// "single" | "split_coupon" | "none"
    #[serde(default)]
    pay_mode: String,
    #[serde(default)]
    pay_account_id: String,
    /// "new" | "existing" | "skip"
    #[serde(default)]
    coupon_pay_mode: String,
    #[serde(default)]
    coupon_account_id: String,
    #[serde(default)]
    existing_coupon_bill_id: String,
    #[serde(default)]
    store_account_id: String,
    #[serde(default)]
    category_id: String,
    #[serde(default)]
    happened_at: String,
    #[serde(default)]
    bill_note: String,
}

fn parse_optional_id(raw: &str, label: &str) -> HandlerResult<Option<i64>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return Ok(None);
    }
    let id = trimmed
        .parse::<i64>()
        .map_err(|_| bad_request(&format!("{label}无效")))?;
    if id <= 0 {
        Ok(None)
    } else {
        Ok(Some(id))
    }
}

pub async fn form(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
) -> HandlerResult<Html<String>> {
    let default_currency = currency::default_currency(&state).await.map_err(err500)?;
    let methods = payment_methods::load_payment_methods(&state, &dek, false).await?;
    let default_pm_ids: Vec<i64> = methods
        .iter()
        .filter(|m| m.is_default)
        .map(|m| m.id)
        .collect();
    let pm_options: Vec<EditorPaymentMethodOption> = methods
        .into_iter()
        .map(|m| EditorPaymentMethodOption {
            id: m.id,
            name: m.name,
            has_qr: m.has_qr,
            has_text: !m.detail_text.is_empty(),
            default_account_name: m.default_account_name,
            is_default: m.is_default,
        })
        .collect();

    let accounts_raw = account::Entity::find()
        .order_by_asc(account::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let details: HashMap<i64, account_detail::Model> = account_detail::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|d| (d.account_id, d))
        .collect();
    let names = crate::handlers::bills::account_display_names(&dek, &accounts_raw, &details);
    let accounts: Vec<CheckoutAccountOption> = accounts_raw
        .into_iter()
        .filter(|a| a.kind != "investment")
        .map(|a| CheckoutAccountOption {
            id: a.id,
            name: names
                .get(&a.id)
                .cloned()
                .unwrap_or_else(|| "未命名账户".into()),
            currency: a.currency,
        })
        .collect();

    let categories_raw = category::Entity::find()
        .filter(category::Column::Kind.eq("expense"))
        .order_by_asc(category::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let expense_categories: Vec<CheckoutCategoryOption> = categories_raw
        .into_iter()
        .map(|c| CheckoutCategoryOption {
            id: c.id,
            name: crypto::decrypt_string(&dek, &c.name),
        })
        .collect();
    let default_category_id = expense_categories
        .iter()
        .find(|c| c.name.contains("餐饮") || c.name.contains("聚餐"))
        .or_else(|| expense_categories.first())
        .map(|c| c.id)
        .unwrap_or(0);

    let recent_expenses = load_importable_expenses(&state, &dek, 50).await?;

    let default_participants = vec![
        AaParticipantPayload {
            key: "self".into(),
            name: "我".into(),
            is_self: true,
            password: String::new(),
        },
        AaParticipantPayload {
            key: "p1".into(),
            name: "朋友 1".into(),
            is_self: false,
            password: generate_access_code(),
        },
    ];
    let all_keys: Vec<String> = default_participants.iter().map(|p| p.key.clone()).collect();
    let initial_payload = AaSplitPayload {
        title: String::new(),
        settle_currency: default_currency.clone(),
        note: String::new(),
        require_password: false,
        payment_method_ids: default_pm_ids,
        participants: default_participants,
        items: vec![AaItemPayload {
            key: "i1".into(),
            bill_id: None,
            title: String::new(),
            original_currency: default_currency,
            original_cents: 0,
            settled_cents: 0,
            fx_note: String::new(),
            adjustment_cents: 0,
            split_mode: "equal".into(),
            participant_keys: all_keys,
            custom_amounts: HashMap::new(),
        }],
        coupons: Vec::new(),
        manual_totals_enabled: false,
        manual_totals: HashMap::new(),
        settlement_bill_ids: Vec::new(),
    };

    let now = Utc::now().naive_utc();
    let html = AaCheckoutTemplate {
        currencies: currency::CURRENCIES,
        initial_payload_json: serde_json::to_string(&initial_payload).map_err(err500)?,
        payment_methods_json: serde_json::to_string(&pm_options).map_err(err500)?,
        accounts,
        expense_categories,
        default_category_id,
        recent_expenses_json: serde_json::to_string(&recent_expenses).map_err(err500)?,
        default_happened_at: now.format(TIME_FMT).to_string(),
        default_expires_at: (now + Duration::days(30)).format(TIME_FMT).to_string(),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn submit(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Form(form): Form<CheckoutSubmitForm>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    let mut payload: AaSplitPayload = serde_json::from_str(&form.payload_json)
        .map_err(|_| bad_request("买单助手数据格式无效"))?;
    for p in &mut payload.participants {
        p.name = p.name.trim().to_string();
        if !p.is_self && payload.require_password && p.password.trim().is_empty() {
            p.password = generate_access_code();
        } else {
            p.password = p.password.trim().to_string();
        }
    }
    let computed = compute_split(&payload)?;
    let share_enabled = checkbox_enabled(&form.share_enabled);
    let expires_at = if share_enabled {
        parse_expires_at(&form.expires_at)?
    } else {
        None
    };

    let pay_mode = match form.pay_mode.trim() {
        "split_coupon" => "split_coupon",
        "none" => "none",
        _ => "single",
    };

    let needs_bill = pay_mode == "single"
        || (pay_mode == "split_coupon"
            && (computed.store_cash_cents > 0
                || (computed.coupon_cost_cents > 0 && form.coupon_pay_mode.trim() == "new")));

    let (happened_at, expense_cat) = if needs_bill {
        let dt = NaiveDateTime::parse_from_str(form.happened_at.trim(), TIME_FMT)
            .map_err(|_| bad_request("买单时间格式不正确"))?;
        crate::handlers::validate_occurred_at(dt)?;
        crate::handlers::validate_entry_time_lock(&state.db, dt).await?;
        let cat_id = parse_optional_id(&form.category_id, "支出分类")?
            .ok_or_else(|| bad_request("请选择支出分类"))?;
        let cat = category::Entity::find_by_id(cat_id)
            .one(&state.db)
            .await
            .map_err(err500)?
            .ok_or_else(|| bad_request("所选支出分类不存在"))?;
        if cat.kind != "expense" {
            return Err(bad_request("买单扣款必须选择支出分类"));
        }
        (Some(dt), Some(cat))
    } else {
        (None, None)
    };

    let now = Utc::now().naive_utc();
    let (token_hash_opt, encrypted_token, share_salt, public_snapshot, per_person_crypto) =
        if share_enabled {
            let raw_token = crypto::random_bytes::<32>();
            let token_str = URL_SAFE_NO_PAD.encode(raw_token);
            let salt = crypto::random_bytes::<16>().to_vec();
            let pms =
                selected_public_payment_methods(&state, &dek, &payload.payment_method_ids).await?;
            let (snapshot, slices) =
                build_public_snapshots(&payload, &computed, &pms, now, &raw_token, &salt)?;
            (
                Some(token_hash(&raw_token)),
                crypto::encrypt(&dek, token_str.as_bytes()),
                salt,
                snapshot,
                slices,
            )
        } else {
            (
                None,
                String::new(),
                Vec::new(),
                String::new(),
                HashMap::new(),
            )
        };

    let transaction = state.db.begin().await.map_err(err500)?;
    let mut settlement_bills: Vec<(i64, i64)> = Vec::new();
    let base_note = if form.bill_note.trim().is_empty() {
        if computed.coupon_summary.is_empty() {
            payload.title.trim().to_string()
        } else {
            format!("{}（{}）", payload.title.trim(), computed.coupon_summary)
        }
    } else {
        form.bill_note.trim().to_string()
    };

    let create_expense_on =
        |acc_id: i64, cents: i64, note_str: String, cat: &category::Model, dt: NaiveDateTime| {
            let cat_name = crypto::decrypt_string(&dek, &cat.name);
            bill::ActiveModel {
                account_id: Set(acc_id),
                kind: Set("expense".into()),
                amount: Set(crypto::encrypt_cents(&dek, cents)),
                category: Set(crypto::encrypt(&dek, cat_name.as_bytes())),
                category_id: Set(Some(cat.id)),
                is_food: Set(cat.is_food),
                is_private: Set(false),
                is_aa: Set(true),
                aa_of_bill_id: Set(None),
                note: Set(crypto::encrypt(&dek, note_str.as_bytes())),
                happened_at: Set(dt),
                refund_of_bill_id: Set(None),
                created_at: Set(Utc::now()),
                ..Default::default()
            }
        };

    if pay_mode == "single" {
        let acc_id = parse_optional_id(&form.pay_account_id, "扣款账户")?
            .ok_or_else(|| bad_request("请选择扣款账户"))?;
        let acc = account::Entity::find_by_id(acc_id)
            .one(&transaction)
            .await
            .map_err(err500)?
            .ok_or_else(|| bad_request("扣款账户不存在"))?;
        if acc.kind == "investment" {
            return Err(bad_request("投资分类不能直接付款，请选择具体账户"));
        }
        if acc.currency != payload.settle_currency {
            return Err(bad_request(&format!(
                "扣款账户币种（{}）与结算币种（{}）不一致",
                acc.currency, payload.settle_currency
            )));
        }
        crate::handlers::accounts::ensure_balance_delta_on(
            &transaction,
            &dek,
            acc.id,
            -computed.total_cents,
        )
        .await?;
        let cat = expense_cat.as_ref().ok_or_else(|| err500("缺少支出分类"))?;
        let dt = happened_at.ok_or_else(|| err500("缺少买单时间"))?;
        let inserted = create_expense_on(acc.id, computed.total_cents, base_note, cat, dt)
            .insert(&transaction)
            .await
            .map_err(err500)?;
        settlement_bills.push((inserted.id, computed.total_cents));
    } else if pay_mode == "split_coupon" {
        let mut deltas: HashMap<i64, i64> = HashMap::new();
        let mut to_create: Vec<(i64, i64, String)> = Vec::new();
        if computed.coupon_cost_cents > 0 {
            match form.coupon_pay_mode.trim() {
                "existing" => {
                    if let Some(existing_id) =
                        parse_optional_id(&form.existing_coupon_bill_id, "已有买券支出")?
                    {
                        let existing_bill = bill::Entity::find_by_id(existing_id)
                            .one(&transaction)
                            .await
                            .map_err(err500)?
                            .ok_or_else(|| bad_request("所选已有买券支出账单不存在"))?;
                        if existing_bill.kind != "expense"
                            || existing_bill.is_private
                            || existing_bill.refund_of_bill_id.is_some()
                        {
                            return Err(bad_request("只能关联普通未退款支出作为买券账单"));
                        }
                        if !existing_bill.is_aa {
                            let mut active_b: bill::ActiveModel = existing_bill.into();
                            active_b.is_aa = Set(true);
                            active_b.update(&transaction).await.map_err(err500)?;
                        }
                        settlement_bills.push((existing_id, computed.coupon_cost_cents));
                    }
                }
                "skip" => {}
                _ => {
                    let c_acc_id = parse_optional_id(&form.coupon_account_id, "买券扣款账户")?
                        .ok_or_else(|| bad_request("请选择买券扣款账户"))?;
                    let c_acc = account::Entity::find_by_id(c_acc_id)
                        .one(&transaction)
                        .await
                        .map_err(err500)?
                        .ok_or_else(|| bad_request("买券扣款账户不存在"))?;
                    if c_acc.kind == "investment" {
                        return Err(bad_request("投资分类不能直接付款"));
                    }
                    if c_acc.currency != payload.settle_currency {
                        return Err(bad_request(&format!(
                            "买券账户币种（{}）与结算币种（{}）不一致",
                            c_acc.currency, payload.settle_currency
                        )));
                    }
                    *deltas.entry(c_acc.id).or_insert(0) -= computed.coupon_cost_cents;
                    to_create.push((
                        c_acc.id,
                        computed.coupon_cost_cents,
                        format!("{} · 买券实付", payload.title.trim()),
                    ));
                }
            }
        }
        if computed.store_cash_cents > 0 {
            let s_acc_id = parse_optional_id(&form.store_account_id, "门店尾款扣款账户")?
                .ok_or_else(|| bad_request("请选择门店尾款扣款账户"))?;
            let s_acc = account::Entity::find_by_id(s_acc_id)
                .one(&transaction)
                .await
                .map_err(err500)?
                .ok_or_else(|| bad_request("门店尾款扣款账户不存在"))?;
            if s_acc.kind == "investment" {
                return Err(bad_request("投资分类不能直接付款"));
            }
            if s_acc.currency != payload.settle_currency {
                return Err(bad_request(&format!(
                    "门店尾款账户币种（{}）与结算币种（{}）不一致",
                    s_acc.currency, payload.settle_currency
                )));
            }
            *deltas.entry(s_acc.id).or_insert(0) -= computed.store_cash_cents;
            to_create.push((
                s_acc.id,
                computed.store_cash_cents,
                format!("{} · 门店尾款", payload.title.trim()),
            ));
        }
        for (acc_id, delta) in deltas {
            crate::handlers::accounts::ensure_balance_delta_on(&transaction, &dek, acc_id, delta)
                .await?;
        }
        if !to_create.is_empty() {
            let cat = expense_cat.as_ref().ok_or_else(|| err500("缺少支出分类"))?;
            let dt = happened_at.ok_or_else(|| err500("缺少买单时间"))?;
            for (acc_id, cents, note_str) in to_create {
                let inserted = create_expense_on(acc_id, cents, note_str, cat, dt)
                    .insert(&transaction)
                    .await
                    .map_err(err500)?;
                settlement_bills.push((inserted.id, cents));
            }
        }
    }

    payload.settlement_bill_ids = settlement_bills;
    let payload_bytes = serde_json::to_vec(&payload).map_err(err500)?;
    let source_bill_ids = format_source_bill_ids(&payload);

    let created = aa_split::ActiveModel {
        payload: Set(crypto::encrypt(&dek, &payload_bytes)),
        source_bill_ids: Set(source_bill_ids),
        share_enabled: Set(share_enabled),
        require_password: Set(payload.require_password),
        token_hash: Set(token_hash_opt),
        token: Set(encrypted_token),
        share_salt: Set(share_salt),
        public_snapshot: Set(public_snapshot),
        expires_at: Set(expires_at),
        status: Set("open".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&transaction)
    .await
    .map_err(err500)?;

    for p in &computed.participants {
        let (code_hash, public_slice) = per_person_crypto
            .get(&p.key)
            .cloned()
            .unwrap_or_else(|| (Vec::new(), String::new()));
        aa_split_participant::ActiveModel {
            split_id: Set(created.id),
            participant_key: Set(p.key.clone()),
            is_self: Set(p.is_self),
            code_hash: Set(code_hash),
            public_slice: Set(public_slice),
            status: Set(if p.is_self { "self" } else { "unpaid" }.into()),
            claimed_at: Set(None),
            claim_note: Set(String::new()),
            confirmed_at: Set(None),
            confirmed_amount: Set(String::new()),
            confirmed_bill_ids: Set("[]".into()),
            ..Default::default()
        }
        .insert(&transaction)
        .await
        .map_err(err500)?;
    }

    transaction.commit().await.map_err(err500)?;
    Ok(Redirect::to(&format!("/aa/{}", created.id)))
}
