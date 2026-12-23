pub mod checkout;
pub mod payment_methods;
pub mod public;

use askama::Template;
use axum::{
    extract::{Extension, Path, Query, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    Form, Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{Duration, NaiveDate, NaiveDateTime, Utc};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, Set,
    TransactionTrait,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
};
use zeroize::Zeroizing;

use crate::{
    crypto, currency,
    entity::{aa_split, aa_split_participant, account, account_detail, bill, category},
    AppState, SessionDek,
};

type HandlerResult<T> = Result<T, (StatusCode, String)>;

const TIME_FMT: &str = "%Y-%m-%dT%H:%M";
const AA_KEY_CONTEXT: &[u8] = b"haruka aa split key v1\0";
const AA_CODE_LOOKUP_CONTEXT: &[u8] = b"haruka aa code lookup v1\0";

fn err500(error: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

fn bad_request(message: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, message.to_string())
}

pub(crate) fn aa_share_key(token: &[u8], password: &str, salt: &[u8]) -> crypto::Dek {
    let mut material = Zeroizing::new(Vec::with_capacity(
        AA_KEY_CONTEXT.len() + token.len() + password.len(),
    ));
    material.extend_from_slice(AA_KEY_CONTEXT);
    material.extend_from_slice(token);
    material.extend_from_slice(password.as_bytes());
    crypto::derive_key(material.as_slice(), salt)
}

pub(crate) fn aa_code_lookup_hash(salt: &[u8], code: &str) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(AA_CODE_LOOKUP_CONTEXT);
    hasher.update(salt);
    hasher.update(code.as_bytes());
    hasher.finalize().to_vec()
}

pub(crate) fn decode_token(token: &str) -> Option<Zeroizing<Vec<u8>>> {
    if token.len() != 43 {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(token).ok()?;
    (bytes.len() == 32).then(|| Zeroizing::new(bytes))
}

pub(crate) fn token_hash(token: &[u8]) -> Vec<u8> {
    Sha256::digest(token).to_vec()
}

fn generate_access_code() -> String {
    const ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let random = crypto::random_bytes::<6>();
    random
        .iter()
        .map(|byte| ALPHABET[(*byte as usize) % ALPHABET.len()] as char)
        .collect()
}

fn format_source_bill_ids(payload: &AaSplitPayload) -> String {
    let mut ids: Vec<i64> = payload
        .items
        .iter()
        .filter_map(|item| item.bill_id)
        .collect();
    for &(bid, _) in &payload.settlement_bill_ids {
        if bid > 0 {
            ids.push(bid);
        }
    }
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        String::new()
    } else {
        format!(
            ",{},",
            ids.into_iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",")
        )
    }
}

fn default_coupon_count() -> i32 {
    1
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct AaCouponPayload {
    #[serde(default)]
    pub(crate) name: String,
    pub(crate) cost_cents: i64,
    pub(crate) value_cents: i64,
    #[serde(default = "default_coupon_count")]
    pub(crate) count: i32,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct AaSplitPayload {
    pub(crate) title: String,
    pub(crate) settle_currency: String,
    #[serde(default)]
    pub(crate) note: String,
    #[serde(default)]
    pub(crate) require_password: bool,
    #[serde(default)]
    pub(crate) payment_method_ids: Vec<i64>,
    pub(crate) participants: Vec<AaParticipantPayload>,
    pub(crate) items: Vec<AaItemPayload>,
    #[serde(default)]
    pub(crate) coupons: Vec<AaCouponPayload>,
    #[serde(default)]
    pub(crate) manual_totals_enabled: bool,
    #[serde(default)]
    pub(crate) manual_totals: HashMap<String, i64>,
    /// 买单助手一次扣款生成的支出账单列表：(bill_id, 权重分)，用于确认收款时自动挂钩抵消。
    #[serde(default)]
    pub(crate) settlement_bill_ids: Vec<(i64, i64)>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct AaParticipantPayload {
    pub(crate) key: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) is_self: bool,
    #[serde(default)]
    pub(crate) password: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct AaItemPayload {
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) bill_id: Option<i64>,
    pub(crate) title: String,
    pub(crate) original_currency: String,
    pub(crate) original_cents: i64,
    pub(crate) settled_cents: i64,
    #[serde(default)]
    pub(crate) fx_note: String,
    #[serde(default)]
    pub(crate) adjustment_cents: i64,
    /// "equal" | "custom"
    pub(crate) split_mode: String,
    pub(crate) participant_keys: Vec<String>,
    #[serde(default)]
    pub(crate) custom_amounts: HashMap<String, i64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PublicPaymentMethod {
    pub(crate) name: String,
    pub(crate) detail_text: String,
    pub(crate) qr_data_url: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PublicItemBreakdown {
    pub(crate) title: String,
    pub(crate) original_amount: String,
    pub(crate) settled_amount: String,
    pub(crate) fx_note: String,
    pub(crate) adjustment_text: String,
    pub(crate) split_desc: String,
    pub(crate) share_amount: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PublicParticipantSlice {
    pub(crate) title: String,
    pub(crate) note: String,
    pub(crate) settle_currency: String,
    pub(crate) created_at: String,
    #[serde(default)]
    pub(crate) gross_total: String,
    #[serde(default)]
    pub(crate) coupon_summary: String,
    pub(crate) participant_key: String,
    pub(crate) participant_name: String,
    pub(crate) amount_due: String,
    pub(crate) amount_cents: i64,
    #[serde(default)]
    pub(crate) discount_note: String,
    pub(crate) items: Vec<PublicItemBreakdown>,
    pub(crate) payment_methods: Vec<PublicPaymentMethod>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PublicOpenParticipant {
    pub(crate) key: String,
    pub(crate) name: String,
    pub(crate) is_self: bool,
    pub(crate) amount_due: String,
    pub(crate) amount_cents: i64,
    #[serde(default)]
    pub(crate) discount_note: String,
    pub(crate) items: Vec<PublicItemBreakdown>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PublicOpenSnapshot {
    pub(crate) title: String,
    pub(crate) note: String,
    pub(crate) settle_currency: String,
    pub(crate) total_amount: String,
    #[serde(default)]
    pub(crate) gross_total: String,
    #[serde(default)]
    pub(crate) coupon_summary: String,
    pub(crate) created_at: String,
    pub(crate) require_password: bool,
    #[serde(default)]
    pub(crate) participants: Vec<PublicOpenParticipant>,
    #[serde(default)]
    pub(crate) payment_methods: Vec<PublicPaymentMethod>,
}

#[derive(Clone)]
pub(crate) struct ComputedItemShare {
    pub(crate) item_title: String,
    pub(crate) bill_id: Option<i64>,
    pub(crate) original_amount: String,
    pub(crate) settled_amount: String,
    pub(crate) fx_note: String,
    pub(crate) adjustment_text: String,
    pub(crate) split_desc: String,
    pub(crate) share_cents: i64,
}

#[derive(Clone)]
pub(crate) struct ComputedParticipant {
    pub(crate) key: String,
    pub(crate) name: String,
    pub(crate) is_self: bool,
    pub(crate) password: String,
    pub(crate) gross_cents: i64,
    pub(crate) total_cents: i64,
    pub(crate) discount_note: String,
    pub(crate) shares: Vec<ComputedItemShare>,
}

pub(crate) struct ComputedSplit {
    pub(crate) gross_cents: i64,
    pub(crate) coupon_cost_cents: i64,
    pub(crate) store_cash_cents: i64,
    pub(crate) total_cents: i64,
    pub(crate) coupon_summary: String,
    pub(crate) participants: Vec<ComputedParticipant>,
}

pub(crate) fn compute_split(payload: &AaSplitPayload) -> HandlerResult<ComputedSplit> {
    if payload.title.trim().is_empty() || payload.title.chars().count() > 100 {
        return Err(bad_request("结算单标题不能为空，且最多 100 字"));
    }
    if !currency::valid(&payload.settle_currency) {
        return Err(bad_request("结算币种无效"));
    }
    if payload.note.chars().count() > 1000 {
        return Err(bad_request("备注不能超过 1000 字"));
    }
    if payload.participants.len() < 2 {
        return Err(bad_request("至少需要 2 位参与人（例如本人 + 1 位朋友）"));
    }
    if payload.participants.len() > 50 {
        return Err(bad_request("参与人最多 50 位"));
    }
    if payload.items.is_empty() {
        return Err(bad_request("请至少添加 1 条消费明细"));
    }
    if payload.items.len() > 100 {
        return Err(bad_request("单张结算单最多包含 100 条明细"));
    }

    let mut seen_keys = HashSet::new();
    let mut seen_codes = HashSet::new();
    let mut self_count = 0usize;
    let mut self_key: Option<String> = None;
    for p in &payload.participants {
        let key = p.key.trim();
        if key.is_empty() || key.len() > 32 || !seen_keys.insert(key.to_string()) {
            return Err(bad_request("参与人标识无效或重复"));
        }
        let name = p.name.trim();
        if name.is_empty() || name.chars().count() > 40 {
            return Err(bad_request("参与人昵称不能为空，且最多 40 字"));
        }
        if p.is_self {
            self_count += 1;
            self_key = Some(key.to_string());
        } else if payload.require_password {
            let code = p.password.trim();
            if code.is_empty() || code.chars().count() > 40 {
                return Err(bad_request(&format!(
                    "开启密码保护时，请为「{name}」设置查看密码"
                )));
            }
            if !seen_codes.insert(code.to_string()) {
                return Err(bad_request("同一张结算单内，每位参与人的查看密码不能重复"));
            }
        }
    }
    if self_count > 1 {
        return Err(bad_request("只能标记一位参与人为本人"));
    }

    let mut computed_map: HashMap<String, ComputedParticipant> = payload
        .participants
        .iter()
        .map(|p| {
            (
                p.key.clone(),
                ComputedParticipant {
                    key: p.key.clone(),
                    name: p.name.trim().to_string(),
                    is_self: p.is_self,
                    password: p.password.trim().to_string(),
                    gross_cents: 0,
                    total_cents: 0,
                    discount_note: String::new(),
                    shares: Vec::new(),
                },
            )
        })
        .collect();

    let mut total_cents = 0i64;
    for (idx, item) in payload.items.iter().enumerate() {
        let title = item.title.trim();
        if title.is_empty() || title.chars().count() > 100 {
            return Err(bad_request(&format!("第 {} 条明细名称不能为空", idx + 1)));
        }
        if !currency::valid(&item.original_currency) {
            return Err(bad_request(&format!("明细「{title}」的原币种无效")));
        }
        if item.original_cents <= 0 || item.settled_cents <= 0 {
            return Err(bad_request(&format!("明细「{title}」的金额必须大于 0")));
        }
        let final_cents = item
            .settled_cents
            .checked_add(item.adjustment_cents)
            .ok_or_else(|| bad_request("金额超出范围"))?;
        if final_cents <= 0 {
            return Err(bad_request(&format!(
                "明细「{title}」折算调整后的金额必须大于 0"
            )));
        }
        total_cents = total_cents
            .checked_add(final_cents)
            .ok_or_else(|| bad_request("总金额超出范围"))?;

        let mut unique_participants = Vec::new();
        let mut seen_item_p = HashSet::new();
        for key in &item.participant_keys {
            if !computed_map.contains_key(key) {
                return Err(bad_request(&format!("明细「{title}」包含无效参与人")));
            }
            if seen_item_p.insert(key.clone()) {
                unique_participants.push(key.clone());
            }
        }
        if unique_participants.is_empty() {
            return Err(bad_request(&format!(
                "明细「{title}」至少要勾选 1 位参与分摊的人"
            )));
        }

        let adjustment_text = if item.adjustment_cents > 0 {
            format!(
                "附加费 +{}",
                currency::format(item.adjustment_cents, &payload.settle_currency)
            )
        } else if item.adjustment_cents < 0 {
            format!(
                "优惠 -{}",
                currency::format(
                    item.adjustment_cents.saturating_neg(),
                    &payload.settle_currency
                )
            )
        } else {
            String::new()
        };

        let original_amount = currency::format(item.original_cents, &item.original_currency);
        let settled_amount = currency::format(final_cents, &payload.settle_currency);

        let shares: Vec<(String, i64)> = if item.split_mode == "custom" {
            let mut sum = 0i64;
            let mut list = Vec::with_capacity(unique_participants.len());
            for key in &unique_participants {
                let cents = item.custom_amounts.get(key).copied().unwrap_or(0);
                if cents < 0 {
                    return Err(bad_request(&format!(
                        "明细「{title}」的自定义分摊金额不能为负数"
                    )));
                }
                sum = sum
                    .checked_add(cents)
                    .ok_or_else(|| bad_request("分摊金额超出范围"))?;
                list.push((key.clone(), cents));
            }
            if sum != final_cents {
                return Err(bad_request(&format!(
                    "明细「{title}」自定义分摊合计为 {}，与折算后金额 {} 不一致",
                    currency::format(sum, &payload.settle_currency),
                    settled_amount
                )));
            }
            list
        } else {
            let count = unique_participants.len() as i64;
            let base = final_cents / count;
            let mut rem = final_cents % count;
            // 把 1 分尾差优先放到本人头上，避免朋友多付 1 分。
            let mut order = unique_participants.clone();
            if let Some(ref sk) = self_key {
                if let Some(pos) = order.iter().position(|k| k == sk) {
                    let s = order.remove(pos);
                    order.insert(0, s);
                }
            }
            let mut map = HashMap::new();
            for key in order {
                let extra = if rem > 0 {
                    rem -= 1;
                    1
                } else {
                    0
                };
                map.insert(key, base + extra);
            }
            unique_participants
                .iter()
                .map(|key| (key.clone(), map[key]))
                .collect()
        };

        let split_desc = if unique_participants.len() == 1 {
            let solo_name = computed_map
                .get(&unique_participants[0])
                .map(|p| p.name.as_str())
                .unwrap_or("单人");
            format!("{solo_name} 独享")
        } else if item.split_mode == "custom" {
            format!("{} 人自定义分摊", unique_participants.len())
        } else {
            format!("{} 人均摊", unique_participants.len())
        };

        for (key, share_cents) in shares {
            if let Some(entry) = computed_map.get_mut(&key) {
                entry.gross_cents = entry
                    .gross_cents
                    .checked_add(share_cents)
                    .ok_or_else(|| bad_request("个人应付金额超出范围"))?;
                entry.total_cents = entry.gross_cents;
                entry.shares.push(ComputedItemShare {
                    item_title: title.to_string(),
                    bill_id: item.bill_id,
                    original_amount: original_amount.clone(),
                    settled_amount: settled_amount.clone(),
                    fx_note: item.fx_note.trim().to_string(),
                    adjustment_text: adjustment_text.clone(),
                    split_desc: split_desc.clone(),
                    share_cents,
                });
            }
        }
    }

    let gross_cents = total_cents;
    let mut coupon_cost_cents = 0i64;
    let mut coupon_value_cents = 0i64;
    let mut coupon_parts = Vec::new();
    for coupon in &payload.coupons {
        if coupon.count <= 0 || coupon.count > 100 {
            return Err(bad_request("券的数量必须在 1 到 100 之间"));
        }
        if coupon.cost_cents < 0 || coupon.value_cents <= 0 {
            return Err(bad_request("买券实付不能为负，抵扣面额必须大于 0"));
        }
        let count = i64::from(coupon.count);
        let cost = coupon
            .cost_cents
            .checked_mul(count)
            .ok_or_else(|| bad_request("券金额超出范围"))?;
        let val = coupon
            .value_cents
            .checked_mul(count)
            .ok_or_else(|| bad_request("券金额超出范围"))?;
        coupon_cost_cents = coupon_cost_cents
            .checked_add(cost)
            .ok_or_else(|| bad_request("券金额超出范围"))?;
        coupon_value_cents = coupon_value_cents
            .checked_add(val)
            .ok_or_else(|| bad_request("券金额超出范围"))?;
        let cname = if coupon.name.trim().is_empty() {
            "代金券".to_string()
        } else {
            coupon.name.trim().to_string()
        };
        let qty_suffix = if coupon.count > 1 {
            format!(" ×{}", coupon.count)
        } else {
            String::new()
        };
        coupon_parts.push(format!(
            "{cname}（{} 抵 {}{qty_suffix}）",
            currency::format(coupon.cost_cents, &payload.settle_currency),
            currency::format(coupon.value_cents, &payload.settle_currency),
        ));
    }

    let store_cash_cents = gross_cents.saturating_sub(coupon_value_cents);
    let final_total_cents = store_cash_cents
        .checked_add(coupon_cost_cents)
        .ok_or_else(|| bad_request("实付总金额超出范围"))?;
    if final_total_cents <= 0 {
        return Err(bad_request("用券折算后的实付总金额必须大于 0"));
    }

    let coupon_summary = if !payload.coupons.is_empty() {
        let saved = gross_cents.saturating_sub(final_total_cents);
        let saved_str = if saved > 0 {
            format!(
                "，净省 {}",
                currency::format(saved, &payload.settle_currency)
            )
        } else if saved < 0 {
            format!(
                "，多付 {}",
                currency::format(saved.saturating_neg(), &payload.settle_currency)
            )
        } else {
            String::new()
        };
        format!(
            "原价 {} · 用券：{}（实付 {} 抵 {}，门店尾款 {}）· 实付合计 {}{saved_str}",
            currency::format(gross_cents, &payload.settle_currency),
            coupon_parts.join(" + "),
            currency::format(coupon_cost_cents, &payload.settle_currency),
            currency::format(coupon_value_cents, &payload.settle_currency),
            currency::format(store_cash_cents, &payload.settle_currency),
            currency::format(final_total_cents, &payload.settle_currency),
        )
    } else {
        String::new()
    };

    let mut participants: Vec<ComputedParticipant> = payload
        .participants
        .iter()
        .filter_map(|p| computed_map.remove(&p.key))
        .collect();

    if payload.manual_totals_enabled {
        let mut manual_sum = 0i64;
        for p in &mut participants {
            let cents = payload.manual_totals.get(&p.key).copied().unwrap_or(0);
            if cents < 0 {
                return Err(bad_request(&format!(
                    "参与人「{}」的手动应付金额不能为负数",
                    p.name
                )));
            }
            manual_sum = manual_sum
                .checked_add(cents)
                .ok_or_else(|| bad_request("手动应付金额超出范围"))?;
            p.total_cents = cents;
            if p.gross_cents > 0 && p.gross_cents != cents {
                p.discount_note = format!(
                    "原价小计 {}，已手动设定应付 {}",
                    currency::format(p.gross_cents, &payload.settle_currency),
                    currency::format(cents, &payload.settle_currency),
                );
            } else {
                p.discount_note = "已手动设定每人应付金额".into();
            }
        }
        if manual_sum != final_total_cents {
            return Err(bad_request(&format!(
                "手动填写的每人总应付合计为 {}，与实际总支出 {} 不一致",
                currency::format(manual_sum, &payload.settle_currency),
                currency::format(final_total_cents, &payload.settle_currency),
            )));
        }
    } else if !payload.coupons.is_empty() && final_total_cents != gross_cents {
        // 按各人原价小计占比分摊用券后的真实总支出，1 分尾差优先归本人。
        let mut weighted_indices: Vec<usize> = participants
            .iter()
            .enumerate()
            .filter(|(_, p)| p.gross_cents > 0)
            .map(|(i, _)| i)
            .collect();
        if let Some(self_pos) = weighted_indices
            .iter()
            .position(|&i| participants[i].is_self)
        {
            let s = weighted_indices.remove(self_pos);
            weighted_indices.push(s); // 放到最后一项，吸收整数舍入尾差
        }
        let weight_sum: i64 = weighted_indices
            .iter()
            .map(|&i| participants[i].gross_cents)
            .sum();
        if weight_sum > 0 {
            let mut allocated = 0i64;
            for (pos, &idx) in weighted_indices.iter().enumerate() {
                let target = if pos + 1 == weighted_indices.len() {
                    final_total_cents.saturating_sub(allocated)
                } else {
                    let scaled = (i128::from(final_total_cents)
                        * i128::from(participants[idx].gross_cents)
                        + i128::from(weight_sum) / 2)
                        / i128::from(weight_sum);
                    (scaled as i64).clamp(0, final_total_cents.saturating_sub(allocated))
                };
                allocated = allocated.saturating_add(target);
                participants[idx].total_cents = target;
                let gross_fmt =
                    currency::format(participants[idx].gross_cents, &payload.settle_currency);
                let net_fmt = currency::format(target, &payload.settle_currency);
                participants[idx].discount_note =
                    format!("原价小计 {gross_fmt}，按用券折扣折算后应付 {net_fmt}");
            }
        }
    }

    Ok(ComputedSplit {
        gross_cents,
        coupon_cost_cents,
        store_cash_cents,
        total_cents: final_total_cents,
        coupon_summary,
        participants,
    })
}

fn split_amount_by_weights(total: i64, weights: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let weight_sum: i64 = weights.iter().map(|(_, w)| (*w).max(0)).sum();
    if weights.is_empty() || weight_sum <= 0 {
        return Vec::new();
    }
    let mut allocated = Vec::with_capacity(weights.len());
    let mut used = 0i64;
    for (idx, &(bill_id, weight)) in weights.iter().enumerate() {
        let part = if idx + 1 == weights.len() {
            total.saturating_sub(used)
        } else {
            let scaled = (i128::from(total) * i128::from(weight.max(0))
                + i128::from(weight_sum) / 2)
                / i128::from(weight_sum);
            (scaled as i64).clamp(0, total.saturating_sub(used))
        };
        used = used.saturating_add(part);
        allocated.push((bill_id, part));
    }
    allocated
        .into_iter()
        .filter(|(_, part)| *part > 0)
        .collect()
}

fn parse_positive_cents(raw: &str, label: &str) -> HandlerResult<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(bad_request(&format!("{label}不能为空")));
    }
    let decimal = Decimal::from_str(trimmed)
        .map_err(|_| bad_request(&format!("{label}格式不正确")))?
        .round_dp(2);
    if decimal <= Decimal::ZERO {
        return Err(bad_request(&format!("{label}必须大于 0")));
    }
    (decimal * Decimal::from(100))
        .to_i64()
        .ok_or_else(|| bad_request(&format!("{label}超出范围")))
}

fn parse_expires_at(raw: &str) -> HandlerResult<Option<NaiveDateTime>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let dt = NaiveDateTime::parse_from_str(trimmed, TIME_FMT)
        .map_err(|_| bad_request("过期时间格式不正确"))?;
    if dt <= Utc::now().naive_utc() {
        return Err(bad_request("公开链接过期时间必须晚于当前时间"));
    }
    Ok(Some(dt))
}

async fn selected_public_payment_methods(
    state: &AppState,
    dek: &crypto::Dek,
    ids: &[i64],
) -> HandlerResult<Vec<PublicPaymentMethod>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let all = payment_methods::load_payment_methods(state, dek, true).await?;
    let by_id: HashMap<i64, payment_methods::PaymentMethodView> =
        all.into_iter().map(|m| (m.id, m)).collect();
    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    for &id in ids {
        if seen.insert(id) {
            if let Some(method) = by_id.get(&id) {
                selected.push(PublicPaymentMethod {
                    name: method.name.clone(),
                    detail_text: method.detail_text.clone(),
                    qr_data_url: method.qr_data_url.clone(),
                });
            }
        }
    }
    Ok(selected)
}

fn build_public_snapshots(
    payload: &AaSplitPayload,
    computed: &ComputedSplit,
    payment_methods: &[PublicPaymentMethod],
    created_at: NaiveDateTime,
    token_bytes: &[u8],
    salt: &[u8],
) -> HandlerResult<(String, HashMap<String, (Vec<u8>, String)>)> {
    let created_str = created_at.format(TIME_FMT).to_string();
    let total_amount = currency::format(computed.total_cents, &payload.settle_currency);
    let gross_total = if computed.gross_cents != computed.total_cents {
        currency::format(computed.gross_cents, &payload.settle_currency)
    } else {
        String::new()
    };
    let token_key = aa_share_key(token_bytes, "", salt);

    if !payload.require_password {
        let open_participants = computed
            .participants
            .iter()
            .map(|p| PublicOpenParticipant {
                key: p.key.clone(),
                name: p.name.clone(),
                is_self: p.is_self,
                amount_due: currency::format(p.total_cents, &payload.settle_currency),
                amount_cents: p.total_cents,
                discount_note: p.discount_note.clone(),
                items: p
                    .shares
                    .iter()
                    .map(|s| PublicItemBreakdown {
                        title: s.item_title.clone(),
                        original_amount: s.original_amount.clone(),
                        settled_amount: s.settled_amount.clone(),
                        fx_note: s.fx_note.clone(),
                        adjustment_text: s.adjustment_text.clone(),
                        split_desc: s.split_desc.clone(),
                        share_amount: currency::format(s.share_cents, &payload.settle_currency),
                    })
                    .collect(),
            })
            .collect();
        let snapshot = PublicOpenSnapshot {
            title: payload.title.trim().to_string(),
            note: payload.note.trim().to_string(),
            settle_currency: payload.settle_currency.clone(),
            total_amount,
            gross_total,
            coupon_summary: computed.coupon_summary.clone(),
            created_at: created_str,
            require_password: false,
            participants: open_participants,
            payment_methods: payment_methods.to_vec(),
        };
        let bytes = serde_json::to_vec(&snapshot).map_err(err500)?;
        let encrypted = crypto::encrypt(&token_key, &bytes);
        return Ok((encrypted, HashMap::new()));
    }

    // 密码模式：public_snapshot 仅存标题和元信息，绝不包含参与人姓名、金额或收款码。
    let header_snapshot = PublicOpenSnapshot {
        title: payload.title.trim().to_string(),
        note: payload.note.trim().to_string(),
        settle_currency: payload.settle_currency.clone(),
        total_amount: String::new(),
        gross_total: String::new(),
        coupon_summary: String::new(),
        created_at: created_str.clone(),
        require_password: true,
        participants: Vec::new(),
        payment_methods: Vec::new(),
    };
    let header_bytes = serde_json::to_vec(&header_snapshot).map_err(err500)?;
    let encrypted_header = crypto::encrypt(&token_key, &header_bytes);

    let mut per_person = HashMap::new();
    for p in &computed.participants {
        if p.is_self {
            continue;
        }
        let code = p.password.trim();
        let code_hash = aa_code_lookup_hash(salt, code);
        let person_key = aa_share_key(token_bytes, code, salt);
        let slice = PublicParticipantSlice {
            title: payload.title.trim().to_string(),
            note: payload.note.trim().to_string(),
            settle_currency: payload.settle_currency.clone(),
            created_at: created_str.clone(),
            gross_total: gross_total.clone(),
            coupon_summary: computed.coupon_summary.clone(),
            participant_key: p.key.clone(),
            participant_name: p.name.clone(),
            amount_due: currency::format(p.total_cents, &payload.settle_currency),
            amount_cents: p.total_cents,
            discount_note: p.discount_note.clone(),
            items: p
                .shares
                .iter()
                .map(|s| PublicItemBreakdown {
                    title: s.item_title.clone(),
                    original_amount: s.original_amount.clone(),
                    settled_amount: s.settled_amount.clone(),
                    fx_note: s.fx_note.clone(),
                    adjustment_text: s.adjustment_text.clone(),
                    split_desc: s.split_desc.clone(),
                    share_amount: currency::format(s.share_cents, &payload.settle_currency),
                })
                .collect(),
            payment_methods: payment_methods.to_vec(),
        };
        let slice_bytes = serde_json::to_vec(&slice).map_err(err500)?;
        let encrypted_slice = crypto::encrypt(&person_key, &slice_bytes);
        per_person.insert(p.key.clone(), (code_hash, encrypted_slice));
    }

    Ok((encrypted_header, per_person))
}

pub(crate) async fn revoke_public_shares_for_bill_on<C: ConnectionTrait>(
    db: &C,
    bill_id: i64,
) -> HandlerResult<()> {
    let needle = format!(",{bill_id},");
    let splits = aa_split::Entity::find()
        .filter(aa_split::Column::ShareEnabled.eq(true))
        .filter(aa_split::Column::SourceBillIds.contains(&needle))
        .all(db)
        .await
        .map_err(err500)?;
    for split in splits {
        let split_id = split.id;
        let mut active: aa_split::ActiveModel = split.into();
        active.share_enabled = Set(false);
        active.token_hash = Set(None);
        active.token = Set(String::new());
        active.public_snapshot = Set(String::new());
        active.update(db).await.map_err(err500)?;
        let participants = aa_split_participant::Entity::find()
            .filter(aa_split_participant::Column::SplitId.eq(split_id))
            .all(db)
            .await
            .map_err(err500)?;
        for p in participants {
            let mut active_p: aa_split_participant::ActiveModel = p.into();
            active_p.code_hash = Set(Vec::new());
            active_p.public_slice = Set(String::new());
            active_p.update(db).await.map_err(err500)?;
        }
    }
    Ok(())
}

// ---------- Templates & Views ----------

struct SplitListRow {
    id: i64,
    title: String,
    total_amount: String,
    item_count: usize,
    other_count: usize,
    confirmed_count: usize,
    claimed_count: usize,
    share_enabled: bool,
    require_password: bool,
    status: String,
    created_at: String,
}

#[derive(Template)]
#[template(path = "aa_list.html")]
struct AaListTemplate {
    splits: Vec<SplitListRow>,
    payment_method_count: usize,
}

#[derive(Clone, Serialize)]
struct ImportableExpenseOption {
    id: i64,
    title: String,
    currency: String,
    cents: i64,
    amount_display: String,
    account_name: String,
    happened_at: String,
    is_aa: bool,
}

#[derive(Clone, Serialize)]
struct EditorPaymentMethodOption {
    id: i64,
    name: String,
    has_qr: bool,
    has_text: bool,
    default_account_name: String,
    is_default: bool,
}

#[derive(Template)]
#[template(path = "aa_editor.html")]
struct AaEditorTemplate {
    heading: String,
    action: String,
    cancel_url: String,
    currencies: &'static [currency::CurrencyOption],
    initial_payload_json: String,
    share_enabled: bool,
    expires_at: String,
    payment_methods_json: String,
    expense_bills_json: String,
    locked_participant_keys_json: String,
}

struct DetailItemRow {
    title: String,
    original_amount: String,
    settled_amount: String,
    fx_note: String,
    adjustment_text: String,
    split_desc: String,
    bill_id: i64,
}

struct DetailParticipantRow {
    key: String,
    name: String,
    is_self: bool,
    password: String,
    amount_due: String,
    amount_input: String,
    discount_note: String,
    status: String,
    claimed_at: String,
    claim_note: String,
    confirmed_at: String,
    confirmed_amount: String,
    confirmed_bill_ids: Vec<i64>,
    linked_bill_count: usize,
    breakdown: Vec<PublicItemBreakdown>,
    copy_text: String,
}

#[derive(Clone)]
struct ReceivableAccountOption {
    id: i64,
    name: String,
    currency: String,
}

#[derive(Clone)]
struct IncomeCategoryOption {
    id: i64,
    name: String,
}

#[derive(Clone)]
struct UnlinkedIncomeOption {
    id: i64,
    label: String,
}

#[derive(Template)]
#[template(path = "aa_detail.html")]
struct AaDetailTemplate {
    id: i64,
    title: String,
    note: String,
    settle_currency: String,
    total_amount: String,
    gross_total: String,
    coupon_summary: String,
    manual_totals_enabled: bool,
    status: String,
    share_enabled: bool,
    require_password: bool,
    share_path: String,
    share_expired: bool,
    expires_at: String,
    created_at: String,
    items: Vec<DetailItemRow>,
    participants: Vec<DetailParticipantRow>,
    payment_method_names: Vec<String>,
    accounts: Vec<ReceivableAccountOption>,
    default_account_id: i64,
    income_categories: Vec<IncomeCategoryOption>,
    default_category_id: i64,
    unlinked_incomes: Vec<UnlinkedIncomeOption>,
    default_happened_at: String,
    copy_all_text: String,
}

#[derive(Default, Deserialize)]
pub struct NewAaQuery {
    #[serde(default)]
    bill_ids: String,
}

#[derive(Deserialize)]
pub struct SaveAaForm {
    payload_json: String,
    #[serde(default)]
    share_enabled: String,
    #[serde(default)]
    expires_at: String,
}

#[derive(Deserialize)]
pub struct ConfirmParticipantForm {
    participant_key: String,
    actual_amount: String,
    account_id: i64,
    category_id: i64,
    happened_at: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    allocation_mode: String,
    #[serde(default)]
    single_target_bill_id: String,
}

#[derive(Deserialize)]
pub struct LinkExistingIncomeForm {
    participant_key: String,
    income_bill_id: i64,
}

#[derive(Deserialize)]
pub struct FxQuoteQuery {
    from: String,
    to: String,
    amount: String,
    #[serde(default)]
    date: String,
}

#[derive(Serialize)]
pub struct FxQuoteResponse {
    ok: bool,
    settled_amount: String,
    settled_cents: i64,
    rate_text: String,
}

fn checkbox_enabled(value: &str) -> bool {
    matches!(value.trim(), "true" | "1" | "on")
}

async fn load_importable_expenses(
    state: &AppState,
    dek: &crypto::Dek,
    limit: usize,
) -> HandlerResult<Vec<ImportableExpenseOption>> {
    let accounts = account::Entity::find()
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
    let names = super::bills::account_display_names(dek, &accounts, &details);
    let currencies: HashMap<i64, String> = accounts
        .iter()
        .map(|a| (a.id, a.currency.clone()))
        .collect();
    let default_currency = currency::default_currency(state).await.map_err(err500)?;
    let all_bills = bill::Entity::find()
        .filter(bill::Column::IsPrivate.eq(false))
        .order_by_desc(bill::Column::HappenedAt)
        .order_by_desc(bill::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let mut refunded_by_bill: HashMap<i64, i64> = HashMap::new();
    for item in &all_bills {
        if let Some(orig) = item.refund_of_bill_id {
            let entry = refunded_by_bill.entry(orig).or_insert(0);
            *entry = entry.saturating_add(crypto::decrypt_cents(dek, &item.amount));
        }
    }
    Ok(all_bills
        .into_iter()
        .filter(|b| b.kind == "expense" && b.refund_of_bill_id.is_none())
        .filter_map(|b| {
            let gross = crypto::decrypt_cents(dek, &b.amount);
            let refunded = refunded_by_bill.get(&b.id).copied().unwrap_or(0);
            let cents = gross.saturating_sub(refunded);
            if cents <= 0 {
                return None;
            }
            let cat = crypto::decrypt_string(dek, &b.category);
            let note = crypto::decrypt_string(dek, &b.note);
            let curr = currencies
                .get(&b.account_id)
                .cloned()
                .unwrap_or_else(|| default_currency.clone());
            let title = if note.trim().is_empty() { cat } else { note };
            Some(ImportableExpenseOption {
                id: b.id,
                title,
                amount_display: currency::format(cents, &curr),
                currency: curr,
                cents,
                account_name: names
                    .get(&b.account_id)
                    .cloned()
                    .unwrap_or_else(|| "已删除账户".into()),
                happened_at: b.happened_at.format(TIME_FMT).to_string(),
                is_aa: b.is_aa,
            })
        })
        .take(limit)
        .collect())
}

// ---------- Route Handlers ----------

pub async fn list(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
) -> HandlerResult<Html<String>> {
    let splits = aa_split::Entity::find()
        .order_by_desc(aa_split::Column::UpdatedAt)
        .order_by_desc(aa_split::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let all_participants = aa_split_participant::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let mut by_split: HashMap<i64, Vec<aa_split_participant::Model>> = HashMap::new();
    for p in all_participants {
        by_split.entry(p.split_id).or_default().push(p);
    }
    let methods = payment_methods::load_payment_methods(&state, &dek, false).await?;
    let mut rows = Vec::with_capacity(splits.len());
    for split in splits {
        let payload_str = crypto::decrypt_string(&dek, &split.payload);
        let payload: AaSplitPayload = match serde_json::from_str(&payload_str) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let total_cents = compute_split(&payload)
            .map(|c| c.total_cents)
            .unwrap_or_else(|_| {
                payload
                    .items
                    .iter()
                    .map(|i| i.settled_cents.saturating_add(i.adjustment_cents))
                    .sum()
            });
        let parts = by_split.get(&split.id).map(Vec::as_slice).unwrap_or(&[]);
        let other_count = parts.iter().filter(|p| !p.is_self).count();
        let confirmed_count = parts
            .iter()
            .filter(|p| !p.is_self && p.status == "confirmed")
            .count();
        let claimed_count = parts
            .iter()
            .filter(|p| !p.is_self && p.status == "claimed")
            .count();
        rows.push(SplitListRow {
            id: split.id,
            title: payload.title,
            total_amount: currency::format(total_cents, &payload.settle_currency),
            item_count: payload.items.len(),
            other_count,
            confirmed_count,
            claimed_count,
            share_enabled: split.share_enabled,
            require_password: split.require_password,
            status: split.status,
            created_at: split.created_at.format(TIME_FMT).to_string(),
        });
    }
    let html = AaListTemplate {
        splits: rows,
        payment_method_count: methods.len(),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn new_form(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Query(query): Query<NewAaQuery>,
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
    let expenses = load_importable_expenses(&state, &dek, 120).await?;

    let mut preselected_ids = Vec::new();
    for raw in query.bill_ids.split(',') {
        if let Ok(id) = raw.trim().parse::<i64>() {
            if id > 0 && !preselected_ids.contains(&id) {
                preselected_ids.push(id);
            }
        }
    }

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

    let mut initial_items = Vec::new();
    let mut title_parts = Vec::new();
    let today = Utc::now().date_naive();
    for (idx, bill_id) in preselected_ids.iter().enumerate() {
        if let Some(exp) = expenses.iter().find(|e| e.id == *bill_id) {
            let (settled_cents, fx_note) = if exp.currency == default_currency {
                (exp.cents, String::new())
            } else {
                match currency::rate_with_info(&state, &exp.currency, &default_currency, today)
                    .await
                {
                    Ok(info) => {
                        let converted = (Decimal::new(exp.cents, 2) * info.rate)
                            .round_dp(2)
                            .checked_mul(Decimal::from(100))
                            .and_then(|d| d.to_i64())
                            .unwrap_or(exp.cents)
                            .max(1);
                        let note = format!(
                            "1 {} = {} {}（{}）",
                            exp.currency,
                            info.rate.round_dp(6).normalize(),
                            default_currency,
                            info.rate_date.format("%Y-%m-%d")
                        );
                        (converted, note)
                    }
                    Err(_) => (exp.cents, "汇率未获取，请手动核对折算金额".into()),
                }
            };
            title_parts.push(exp.title.clone());
            initial_items.push(AaItemPayload {
                key: format!("i{}", idx + 1),
                bill_id: Some(exp.id),
                title: exp.title.clone(),
                original_currency: exp.currency.clone(),
                original_cents: exp.cents,
                settled_cents,
                fx_note,
                adjustment_cents: 0,
                split_mode: "equal".into(),
                participant_keys: all_keys.clone(),
                custom_amounts: HashMap::new(),
            });
        }
    }

    let default_title = match title_parts.len() {
        0 => String::new(),
        1 => title_parts[0].clone(),
        n => format!("{} 等 {} 笔 AA", title_parts[0], n),
    };
    if initial_items.is_empty() {
        initial_items.push(AaItemPayload {
            key: "i1".into(),
            bill_id: None,
            title: String::new(),
            original_currency: default_currency.clone(),
            original_cents: 0,
            settled_cents: 0,
            fx_note: String::new(),
            adjustment_cents: 0,
            split_mode: "equal".into(),
            participant_keys: all_keys,
            custom_amounts: HashMap::new(),
        });
    }

    let initial_payload = AaSplitPayload {
        title: default_title,
        settle_currency: default_currency,
        note: String::new(),
        require_password: false,
        payment_method_ids: default_pm_ids,
        participants: default_participants,
        items: initial_items,
        coupons: Vec::new(),
        manual_totals_enabled: false,
        manual_totals: HashMap::new(),
        settlement_bill_ids: Vec::new(),
    };

    let html = AaEditorTemplate {
        heading: "新建 AA 结算".into(),
        action: "/aa".into(),
        cancel_url: "/aa".into(),
        currencies: currency::CURRENCIES,
        initial_payload_json: serde_json::to_string(&initial_payload).map_err(err500)?,
        share_enabled: true,
        expires_at: (Utc::now().naive_utc() + Duration::days(30))
            .format(TIME_FMT)
            .to_string(),
        payment_methods_json: serde_json::to_string(&pm_options).map_err(err500)?,
        expense_bills_json: serde_json::to_string(&expenses).map_err(err500)?,
        locked_participant_keys_json: "[]".into(),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn edit_form(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
) -> HandlerResult<Html<String>> {
    let split = aa_split::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "AA 结算单不存在".into()))?;
    let payload: AaSplitPayload =
        serde_json::from_str(&crypto::decrypt_string(&dek, &split.payload))
            .map_err(|_| err500("AA 结算单数据损坏"))?;
    let participants = aa_split_participant::Entity::find()
        .filter(aa_split_participant::Column::SplitId.eq(id))
        .all(&state.db)
        .await
        .map_err(err500)?;
    let locked_keys: Vec<String> = participants
        .into_iter()
        .filter(|p| p.status == "confirmed")
        .map(|p| p.participant_key)
        .collect();
    let methods = payment_methods::load_payment_methods(&state, &dek, false).await?;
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
    let expenses = load_importable_expenses(&state, &dek, 120).await?;
    let html = AaEditorTemplate {
        heading: format!("编辑 AA 结算 · {}", payload.title),
        action: format!("/aa/{id}/edit"),
        cancel_url: format!("/aa/{id}"),
        currencies: currency::CURRENCIES,
        initial_payload_json: serde_json::to_string(&payload).map_err(err500)?,
        share_enabled: split.share_enabled,
        expires_at: split
            .expires_at
            .map(|dt| dt.format(TIME_FMT).to_string())
            .unwrap_or_default(),
        payment_methods_json: serde_json::to_string(&pm_options).map_err(err500)?,
        expense_bills_json: serde_json::to_string(&expenses).map_err(err500)?,
        locked_participant_keys_json: serde_json::to_string(&locked_keys).map_err(err500)?,
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

async fn validate_linked_bills_and_mark_aa<C: ConnectionTrait>(
    db: &C,
    payload: &AaSplitPayload,
    share_enabled: bool,
) -> HandlerResult<()> {
    let mut seen = HashSet::new();
    for item in &payload.items {
        let Some(bill_id) = item.bill_id else {
            continue;
        };
        if !seen.insert(bill_id) {
            continue;
        }
        let target = bill::Entity::find_by_id(bill_id)
            .one(db)
            .await
            .map_err(err500)?
            .ok_or_else(|| bad_request(&format!("关联的支出账单 #{bill_id} 不存在")))?;
        if target.kind != "expense" || target.refund_of_bill_id.is_some() {
            return Err(bad_request("只能关联普通支出账单作为 AA 明细"));
        }
        if target.is_private && share_enabled {
            return Err(bad_request("包含隐私账单的 AA 结算单不能开启公开收款链接"));
        }
        if !target.is_aa {
            let mut active: bill::ActiveModel = target.into();
            active.is_aa = Set(true);
            active.update(db).await.map_err(err500)?;
        }
    }
    Ok(())
}

pub async fn create(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Form(form): Form<SaveAaForm>,
) -> HandlerResult<Redirect> {
    let mut payload: AaSplitPayload = serde_json::from_str(&form.payload_json)
        .map_err(|_| bad_request("AA 结算单数据格式无效"))?;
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

    let payload_bytes = serde_json::to_vec(&payload).map_err(err500)?;
    let source_bill_ids = format_source_bill_ids(&payload);

    let transaction = state.db.begin().await.map_err(err500)?;
    validate_linked_bills_and_mark_aa(&transaction, &payload, share_enabled).await?;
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

pub async fn update(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
    Form(form): Form<SaveAaForm>,
) -> HandlerResult<Redirect> {
    let existing = aa_split::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "AA 结算单不存在".into()))?;
    let mut payload: AaSplitPayload = serde_json::from_str(&form.payload_json)
        .map_err(|_| bad_request("AA 结算单数据格式无效"))?;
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

    let existing_participants = aa_split_participant::Entity::find()
        .filter(aa_split_participant::Column::SplitId.eq(id))
        .all(&state.db)
        .await
        .map_err(err500)?;
    let new_keys: HashSet<&str> = computed
        .participants
        .iter()
        .map(|p| p.key.as_str())
        .collect();
    for old_p in &existing_participants {
        if old_p.status == "confirmed" && !new_keys.contains(old_p.participant_key.as_str()) {
            return Err(bad_request("已确认入账的参与人不能被删除"));
        }
    }
    let existing_by_key: HashMap<String, aa_split_participant::Model> = existing_participants
        .into_iter()
        .map(|p| (p.participant_key.clone(), p))
        .collect();

    let now = Utc::now().naive_utc();
    // 尽量保留原有链接令牌与盐，避免修改明细后发出去的链接失效。
    let (token_hash_opt, encrypted_token, share_salt, public_snapshot, per_person_crypto) =
        if share_enabled {
            let (raw_token, token_enc, salt) =
                if !existing.token.is_empty() && !existing.share_salt.is_empty() {
                    let decrypted_token_str = crypto::decrypt_string(&dek, &existing.token);
                    if let Some(decoded) = decode_token(&decrypted_token_str) {
                        (
                            decoded.to_vec(),
                            existing.token.clone(),
                            existing.share_salt.clone(),
                        )
                    } else {
                        let fresh = crypto::random_bytes::<32>().to_vec();
                        let s = URL_SAFE_NO_PAD.encode(&fresh);
                        (
                            fresh,
                            crypto::encrypt(&dek, s.as_bytes()),
                            crypto::random_bytes::<16>().to_vec(),
                        )
                    }
                } else {
                    let fresh = crypto::random_bytes::<32>().to_vec();
                    let s = URL_SAFE_NO_PAD.encode(&fresh);
                    (
                        fresh,
                        crypto::encrypt(&dek, s.as_bytes()),
                        crypto::random_bytes::<16>().to_vec(),
                    )
                };
            let pms =
                selected_public_payment_methods(&state, &dek, &payload.payment_method_ids).await?;
            let (snapshot, slices) = build_public_snapshots(
                &payload,
                &computed,
                &pms,
                existing.created_at,
                &raw_token,
                &salt,
            )?;
            (
                Some(token_hash(&raw_token)),
                token_enc,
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

    let payload_bytes = serde_json::to_vec(&payload).map_err(err500)?;
    let source_bill_ids = format_source_bill_ids(&payload);

    let transaction = state.db.begin().await.map_err(err500)?;
    validate_linked_bills_and_mark_aa(&transaction, &payload, share_enabled).await?;

    let mut all_others_confirmed = true;
    let mut has_others = false;

    for (old_key, old_model) in &existing_by_key {
        if !new_keys.contains(old_key.as_str()) {
            aa_split_participant::Entity::delete_by_id(old_model.id)
                .exec(&transaction)
                .await
                .map_err(err500)?;
        }
    }

    for p in &computed.participants {
        let (code_hash, public_slice) = per_person_crypto
            .get(&p.key)
            .cloned()
            .unwrap_or_else(|| (Vec::new(), String::new()));
        if let Some(old_model) = existing_by_key.get(&p.key).cloned() {
            let next_status = if p.is_self {
                "self".to_string()
            } else if old_model.status == "self" {
                "unpaid".to_string()
            } else {
                old_model.status.clone()
            };
            if !p.is_self {
                has_others = true;
                if next_status != "confirmed" {
                    all_others_confirmed = false;
                }
            }
            let mut active_p: aa_split_participant::ActiveModel = old_model.into();
            active_p.is_self = Set(p.is_self);
            active_p.code_hash = Set(code_hash);
            active_p.public_slice = Set(public_slice);
            active_p.status = Set(next_status);
            active_p.update(&transaction).await.map_err(err500)?;
        } else {
            let status = if p.is_self { "self" } else { "unpaid" };
            if !p.is_self {
                has_others = true;
                all_others_confirmed = false;
            }
            aa_split_participant::ActiveModel {
                split_id: Set(id),
                participant_key: Set(p.key.clone()),
                is_self: Set(p.is_self),
                code_hash: Set(code_hash),
                public_slice: Set(public_slice),
                status: Set(status.into()),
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
    }

    let next_split_status = if has_others && all_others_confirmed {
        "settled"
    } else {
        "open"
    };

    let mut active: aa_split::ActiveModel = existing.into();
    active.payload = Set(crypto::encrypt(&dek, &payload_bytes));
    active.source_bill_ids = Set(source_bill_ids);
    active.share_enabled = Set(share_enabled);
    active.require_password = Set(payload.require_password);
    active.token_hash = Set(token_hash_opt);
    active.token = Set(encrypted_token);
    active.share_salt = Set(share_salt);
    active.public_snapshot = Set(public_snapshot);
    active.expires_at = Set(expires_at);
    active.status = Set(next_split_status.into());
    active.updated_at = Set(now);
    active.update(&transaction).await.map_err(err500)?;

    transaction.commit().await.map_err(err500)?;
    Ok(Redirect::to(&format!("/aa/{id}")))
}

pub async fn detail(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
) -> HandlerResult<Html<String>> {
    let split = aa_split::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "AA 结算单不存在".into()))?;
    let payload: AaSplitPayload =
        serde_json::from_str(&crypto::decrypt_string(&dek, &split.payload))
            .map_err(|_| err500("AA 结算单数据损坏"))?;
    let computed = compute_split(&payload)?;
    let db_participants = aa_split_participant::Entity::find()
        .filter(aa_split_participant::Column::SplitId.eq(id))
        .all(&state.db)
        .await
        .map_err(err500)?;
    let db_by_key: HashMap<String, aa_split_participant::Model> = db_participants
        .into_iter()
        .map(|p| (p.participant_key.clone(), p))
        .collect();

    let token_str = if split.share_enabled && !split.token.is_empty() {
        crypto::decrypt_string(&dek, &split.token)
    } else {
        String::new()
    };
    let token_key = if !token_str.is_empty() && !split.share_salt.is_empty() {
        decode_token(&token_str).map(|tb| aa_share_key(tb.as_slice(), "", &split.share_salt))
    } else {
        None
    };
    let share_path = if !token_str.is_empty() {
        format!("/aa/s/{token_str}")
    } else {
        String::new()
    };
    let share_expired = split
        .expires_at
        .is_some_and(|exp| exp <= Utc::now().naive_utc());

    let all_methods = payment_methods::load_payment_methods(&state, &dek, false).await?;
    let pm_by_id: HashMap<i64, payment_methods::PaymentMethodView> =
        all_methods.into_iter().map(|m| (m.id, m)).collect();
    let mut payment_method_names = Vec::new();
    let mut default_account_id = 0i64;
    for pm_id in &payload.payment_method_ids {
        if let Some(m) = pm_by_id.get(pm_id) {
            payment_method_names.push(m.name.clone());
            if default_account_id == 0 && m.default_account_id > 0 {
                default_account_id = m.default_account_id;
            }
        }
    }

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
    let account_names = super::bills::account_display_names(&dek, &accounts_raw, &details);
    let account_currencies: HashMap<i64, String> = accounts_raw
        .iter()
        .map(|a| (a.id, a.currency.clone()))
        .collect();
    let accounts: Vec<ReceivableAccountOption> = accounts_raw
        .iter()
        .filter(|a| a.kind != "investment")
        .map(|a| ReceivableAccountOption {
            id: a.id,
            name: account_names
                .get(&a.id)
                .cloned()
                .unwrap_or_else(|| "未命名账户".into()),
            currency: a.currency.clone(),
        })
        .collect();
    if default_account_id == 0 {
        if let Some(first) = accounts
            .iter()
            .find(|a| a.currency == payload.settle_currency)
            .or_else(|| accounts.first())
        {
            default_account_id = first.id;
        }
    }

    let categories_raw = category::Entity::find()
        .filter(category::Column::Kind.eq("income"))
        .order_by_asc(category::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let income_categories: Vec<IncomeCategoryOption> = categories_raw
        .into_iter()
        .map(|c| IncomeCategoryOption {
            id: c.id,
            name: crypto::decrypt_string(&dek, &c.name),
        })
        .collect();
    let default_category_id = income_categories
        .iter()
        .find(|c| c.name.contains("AA"))
        .or_else(|| income_categories.first())
        .map(|c| c.id)
        .unwrap_or(0);

    let unlinked_incomes: Vec<UnlinkedIncomeOption> = bill::Entity::find()
        .filter(bill::Column::Kind.eq("income"))
        .filter(bill::Column::IsPrivate.eq(false))
        .filter(bill::Column::RefundOfBillId.is_null())
        .filter(bill::Column::AaOfBillId.is_null())
        .order_by_desc(bill::Column::HappenedAt)
        .order_by_desc(bill::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .take(40)
        .map(|b| {
            let cents = crypto::decrypt_cents(&dek, &b.amount);
            let curr = account_currencies
                .get(&b.account_id)
                .map(String::as_str)
                .unwrap_or(&payload.settle_currency);
            let acc_name = account_names
                .get(&b.account_id)
                .map(String::as_str)
                .unwrap_or("账户");
            let note = crypto::decrypt_string(&dek, &b.note);
            let cat = crypto::decrypt_string(&dek, &b.category);
            let desc = if note.is_empty() { cat } else { note };
            UnlinkedIncomeOption {
                id: b.id,
                label: format!(
                    "{} · {} · +{} · {}",
                    b.happened_at.format("%m-%d %H:%M"),
                    acc_name,
                    currency::format(cents, curr),
                    desc
                ),
            }
        })
        .collect();

    let items: Vec<DetailItemRow> = payload
        .items
        .iter()
        .map(|item| {
            let final_cents = item.settled_cents.saturating_add(item.adjustment_cents);
            let adjustment_text = if item.adjustment_cents > 0 {
                format!(
                    "附加费 +{}",
                    currency::format(item.adjustment_cents, &payload.settle_currency)
                )
            } else if item.adjustment_cents < 0 {
                format!(
                    "优惠 -{}",
                    currency::format(
                        item.adjustment_cents.saturating_neg(),
                        &payload.settle_currency
                    )
                )
            } else {
                String::new()
            };
            DetailItemRow {
                title: item.title.clone(),
                original_amount: currency::format(item.original_cents, &item.original_currency),
                settled_amount: currency::format(final_cents, &payload.settle_currency),
                fx_note: item.fx_note.clone(),
                adjustment_text,
                split_desc: if item.split_mode == "custom" {
                    format!("{} 人自定义", item.participant_keys.len())
                } else {
                    format!("{} 人均摊", item.participant_keys.len())
                },
                bill_id: item.bill_id.unwrap_or(0),
            }
        })
        .collect();

    let mut copy_all_lines = vec![format!(
        "【AA 结算】{}（总计 {}）",
        payload.title,
        currency::format(computed.total_cents, &payload.settle_currency)
    )];
    let mut participants = Vec::with_capacity(computed.participants.len());
    for p in &computed.participants {
        let db_p = db_by_key.get(&p.key);
        let status = db_p
            .map(|m| m.status.clone())
            .unwrap_or_else(|| if p.is_self { "self" } else { "unpaid" }.into());
        let claimed_at = db_p
            .and_then(|m| m.claimed_at)
            .map(|dt| dt.format(TIME_FMT).to_string())
            .unwrap_or_default();
        let claim_note = db_p
            .filter(|m| !m.claim_note.is_empty())
            .and_then(|m| {
                token_key
                    .as_ref()
                    .map(|k| crypto::decrypt_string(k, &m.claim_note))
            })
            .unwrap_or_default();
        let confirmed_at = db_p
            .and_then(|m| m.confirmed_at)
            .map(|dt| dt.format(TIME_FMT).to_string())
            .unwrap_or_default();
        let confirmed_amount = db_p
            .filter(|m| !m.confirmed_amount.is_empty())
            .map(|m| {
                currency::format(
                    crypto::decrypt_cents(&dek, &m.confirmed_amount),
                    &payload.settle_currency,
                )
            })
            .unwrap_or_default();
        let confirmed_bill_ids: Vec<i64> = db_p
            .and_then(|m| serde_json::from_str(&m.confirmed_bill_ids).ok())
            .unwrap_or_default();
        let mut linked_bill_ids: HashSet<i64> = p.shares.iter().filter_map(|s| s.bill_id).collect();
        if linked_bill_ids.is_empty() {
            for &(bid, _) in &payload.settlement_bill_ids {
                if bid > 0 {
                    linked_bill_ids.insert(bid);
                }
            }
        }
        let linked_bill_count = linked_bill_ids.len();
        let amount_due = currency::format(p.total_cents, &payload.settle_currency);
        let breakdown: Vec<PublicItemBreakdown> = p
            .shares
            .iter()
            .map(|s| PublicItemBreakdown {
                title: s.item_title.clone(),
                original_amount: s.original_amount.clone(),
                settled_amount: s.settled_amount.clone(),
                fx_note: s.fx_note.clone(),
                adjustment_text: s.adjustment_text.clone(),
                split_desc: s.split_desc.clone(),
                share_amount: currency::format(s.share_cents, &payload.settle_currency),
            })
            .collect();
        let copy_text = if p.is_self {
            String::new()
        } else if payload.require_password {
            format!(
                "{}：{} 应付 {}，查看密码：{}",
                p.name, payload.title, amount_due, p.password
            )
        } else {
            format!("{}：{} 应付 {}", p.name, payload.title, amount_due)
        };
        if !p.is_self {
            copy_all_lines.push(format!("- {}：{}", p.name, amount_due));
        } else {
            copy_all_lines.push(format!("- {}（本人垫付）：{}", p.name, amount_due));
        }
        participants.push(DetailParticipantRow {
            key: p.key.clone(),
            name: p.name.clone(),
            is_self: p.is_self,
            password: p.password.clone(),
            amount_due,
            amount_input: super::fmt_cents(p.total_cents),
            discount_note: p.discount_note.clone(),
            status,
            claimed_at,
            claim_note,
            confirmed_at,
            confirmed_amount,
            confirmed_bill_ids,
            linked_bill_count,
            breakdown,
            copy_text,
        });
    }

    let html = AaDetailTemplate {
        id: split.id,
        title: payload.title,
        note: payload.note,
        settle_currency: payload.settle_currency.clone(),
        total_amount: currency::format(computed.total_cents, &payload.settle_currency),
        gross_total: if computed.gross_cents != computed.total_cents {
            currency::format(computed.gross_cents, &payload.settle_currency)
        } else {
            String::new()
        },
        coupon_summary: computed.coupon_summary,
        manual_totals_enabled: payload.manual_totals_enabled,
        status: split.status,
        share_enabled: split.share_enabled,
        require_password: split.require_password,
        share_path,
        share_expired,
        expires_at: split
            .expires_at
            .map(|dt| dt.format(TIME_FMT).to_string())
            .unwrap_or_default(),
        created_at: split.created_at.format(TIME_FMT).to_string(),
        items,
        participants,
        payment_method_names,
        accounts,
        default_account_id,
        income_categories,
        default_category_id,
        unlinked_incomes,
        default_happened_at: Utc::now().naive_utc().format(TIME_FMT).to_string(),
        copy_all_text: copy_all_lines.join("\n"),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

#[derive(Default, Deserialize)]
pub struct ShareQrQuery {
    #[serde(default)]
    origin: String,
}

fn resolve_share_origin(headers: &HeaderMap, requested: &str) -> String {
    let trimmed = requested.trim().trim_end_matches('/');
    let valid_requested = (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
        && trimmed.len() <= 120
        && trimmed.split_once("://").is_some_and(|(_, rest)| {
            !rest.is_empty() && !rest.contains(['/', '?', '#', ' ', '\t', '\r', '\n'])
        });
    if valid_requested {
        return trimmed.to_string();
    }
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| matches!(*s, "http" | "https"))
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(['/', '?', '#', ' ']))
        .unwrap_or("localhost:3000");
    format!("{proto}://{host}")
}

pub async fn share_qr_svg(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(query): Query<ShareQrQuery>,
) -> HandlerResult<Response> {
    let split = aa_split::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "AA 结算单不存在".into()))?;
    if !split.share_enabled || split.token.is_empty() {
        return Err((StatusCode::NOT_FOUND, "该 AA 结算单未开启公开链接".into()));
    }
    let token = crypto::decrypt_string(&dek, &split.token);
    if token.is_empty() {
        return Err(err500("公开链接令牌无效"));
    }
    let origin = resolve_share_origin(&headers, &query.origin);
    let url = format!("{origin}/aa/s/{token}");
    let svg = crate::qr::render_svg(&url).map_err(err500)?;
    let mut response = svg.into_response();
    let res_headers = response.headers_mut();
    res_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml; charset=utf-8"),
    );
    res_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res_headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

pub async fn revoke_share(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> HandlerResult<Redirect> {
    let split = aa_split::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "AA 结算单不存在".into()))?;
    let transaction = state.db.begin().await.map_err(err500)?;
    let mut active: aa_split::ActiveModel = split.into();
    active.share_enabled = Set(false);
    active.token_hash = Set(None);
    active.token = Set(String::new());
    active.public_snapshot = Set(String::new());
    active.updated_at = Set(Utc::now().naive_utc());
    active.update(&transaction).await.map_err(err500)?;
    let participants = aa_split_participant::Entity::find()
        .filter(aa_split_participant::Column::SplitId.eq(id))
        .all(&transaction)
        .await
        .map_err(err500)?;
    for p in participants {
        let mut active_p: aa_split_participant::ActiveModel = p.into();
        active_p.code_hash = Set(Vec::new());
        active_p.public_slice = Set(String::new());
        active_p.update(&transaction).await.map_err(err500)?;
    }
    transaction.commit().await.map_err(err500)?;
    Ok(Redirect::to(&format!("/aa/{id}")))
}

pub async fn delete_split(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> HandlerResult<Redirect> {
    aa_split::Entity::delete_by_id(id)
        .exec(&state.db)
        .await
        .map_err(err500)?;
    Ok(Redirect::to("/aa"))
}

pub async fn confirm_participant(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
    Form(form): Form<ConfirmParticipantForm>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    let actual_cents = parse_positive_cents(&form.actual_amount, "实际收款金额")?;
    let happened_at = NaiveDateTime::parse_from_str(form.happened_at.trim(), TIME_FMT)
        .map_err(|_| bad_request("入账时间格式不正确"))?;
    super::validate_occurred_at(happened_at)?;
    super::validate_entry_time_lock(&state.db, happened_at).await?;

    let split = aa_split::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "AA 结算单不存在".into()))?;
    let payload: AaSplitPayload =
        serde_json::from_str(&crypto::decrypt_string(&dek, &split.payload))
            .map_err(|_| err500("AA 结算单数据损坏"))?;
    let computed = compute_split(&payload)?;
    let computed_p = computed
        .participants
        .iter()
        .find(|p| p.key == form.participant_key && !p.is_self)
        .ok_or_else(|| bad_request("找不到对应的 AA 参与人"))?;

    let db_p = aa_split_participant::Entity::find()
        .filter(aa_split_participant::Column::SplitId.eq(id))
        .filter(aa_split_participant::Column::ParticipantKey.eq(&form.participant_key))
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("参与人状态记录不存在"))?;
    if db_p.status == "confirmed" {
        return Err(bad_request("该参与人已确认入账，请勿重复入账"));
    }

    let acc = account::Entity::find_by_id(form.account_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("入账账户不存在"))?;
    if acc.kind == "investment" {
        return Err(bad_request("投资分类不能直接收款，请选择具体账户"));
    }

    let cat = category::Entity::find_by_id(form.category_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("所选收入分类不存在"))?;
    if cat.kind != "income" {
        return Err(bad_request("AA 收款必须选择收入分类"));
    }
    let cat_name = crypto::decrypt_string(&dek, &cat.name);

    // 汇总该参与人在各关联支出账单上的分摊权重（按 bill_id 合并）。
    let mut bill_weights_map: HashMap<i64, i64> = HashMap::new();
    let mut bill_order = Vec::new();
    for share in &computed_p.shares {
        if let Some(bid) = share.bill_id {
            if !bill_weights_map.contains_key(&bid) {
                bill_order.push(bid);
            }
            *bill_weights_map.entry(bid).or_insert(0) += share.share_cents;
        }
    }
    let mut bill_weights: Vec<(i64, i64)> = bill_order
        .into_iter()
        .map(|bid| (bid, bill_weights_map[&bid]))
        .collect();
    if bill_weights.is_empty() && !payload.settlement_bill_ids.is_empty() {
        bill_weights = payload
            .settlement_bill_ids
            .iter()
            .copied()
            .filter(|&(bid, w)| bid > 0 && w > 0)
            .collect();
    }

    let note_base = if form.note.trim().is_empty() {
        format!("AA收款 · {}（{}）", computed_p.name, payload.title)
    } else {
        form.note.trim().to_string()
    };

    let transaction = state.db.begin().await.map_err(err500)?;
    super::accounts::ensure_balance_delta_on(&transaction, &dek, acc.id, actual_cents).await?;

    let mut created_ids = Vec::new();
    let allocations: Vec<(Option<i64>, i64)> =
        if form.allocation_mode == "single" || bill_weights.is_empty() {
            let target = form
                .single_target_bill_id
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|v| *v > 0);
            vec![(target, actual_cents)]
        } else if bill_weights.len() == 1 {
            vec![(Some(bill_weights[0].0), actual_cents)]
        } else {
            let parts = split_amount_by_weights(actual_cents, &bill_weights);
            if parts.is_empty() {
                vec![(None, actual_cents)]
            } else {
                parts
                    .into_iter()
                    .map(|(bid, amt)| (Some(bid), amt))
                    .collect()
            }
        };

    for (target_bill_id, part_cents) in allocations {
        let valid_target = if let Some(bid) = target_bill_id {
            if let Some(target_bill) = bill::Entity::find_by_id(bid)
                .one(&transaction)
                .await
                .map_err(err500)?
            {
                if target_bill.kind == "expense"
                    && !target_bill.is_private
                    && target_bill.refund_of_bill_id.is_none()
                {
                    if !target_bill.is_aa {
                        let mut active_target: bill::ActiveModel = target_bill.into();
                        active_target.is_aa = Set(true);
                        active_target.update(&transaction).await.map_err(err500)?;
                    }
                    Some(bid)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let created = bill::ActiveModel {
            account_id: Set(acc.id),
            kind: Set("income".into()),
            amount: Set(crypto::encrypt_cents(&dek, part_cents)),
            category: Set(crypto::encrypt(&dek, cat_name.as_bytes())),
            category_id: Set(Some(cat.id)),
            is_food: Set(false),
            is_private: Set(false),
            is_aa: Set(false),
            aa_of_bill_id: Set(valid_target),
            note: Set(crypto::encrypt(&dek, note_base.as_bytes())),
            happened_at: Set(happened_at),
            refund_of_bill_id: Set(None),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&transaction)
        .await
        .map_err(err500)?;
        created_ids.push(created.id);
    }

    let now = Utc::now().naive_utc();
    let mut active_p: aa_split_participant::ActiveModel = db_p.into();
    active_p.status = Set("confirmed".into());
    active_p.confirmed_at = Set(Some(now));
    active_p.confirmed_amount = Set(crypto::encrypt_cents(&dek, actual_cents));
    active_p.confirmed_bill_ids = Set(serde_json::to_string(&created_ids).map_err(err500)?);
    active_p.update(&transaction).await.map_err(err500)?;

    let remaining_unconfirmed = aa_split_participant::Entity::find()
        .filter(aa_split_participant::Column::SplitId.eq(id))
        .filter(aa_split_participant::Column::IsSelf.eq(false))
        .all(&transaction)
        .await
        .map_err(err500)?
        .into_iter()
        .any(|p| p.status != "confirmed");

    let mut active_split: aa_split::ActiveModel = split.into();
    active_split.status = Set(if remaining_unconfirmed {
        "open"
    } else {
        "settled"
    }
    .into());
    active_split.updated_at = Set(now);
    active_split.update(&transaction).await.map_err(err500)?;

    transaction.commit().await.map_err(err500)?;
    Ok(Redirect::to(&format!("/aa/{id}")))
}

pub async fn link_existing_income(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
    Form(form): Form<LinkExistingIncomeForm>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    let split = aa_split::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "AA 结算单不存在".into()))?;
    let payload: AaSplitPayload =
        serde_json::from_str(&crypto::decrypt_string(&dek, &split.payload))
            .map_err(|_| err500("AA 结算单数据损坏"))?;
    let computed = compute_split(&payload)?;
    let computed_p = computed
        .participants
        .iter()
        .find(|p| p.key == form.participant_key && !p.is_self)
        .ok_or_else(|| bad_request("找不到对应的 AA 参与人"))?;
    let db_p = aa_split_participant::Entity::find()
        .filter(aa_split_participant::Column::SplitId.eq(id))
        .filter(aa_split_participant::Column::ParticipantKey.eq(&form.participant_key))
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("参与人状态记录不存在"))?;
    if db_p.status == "confirmed" {
        return Err(bad_request("该参与人已确认入账"));
    }

    let income = bill::Entity::find_by_id(form.income_bill_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("所选收入账单不存在"))?;
    if income.kind != "income" || income.is_private || income.refund_of_bill_id.is_some() {
        return Err(bad_request("只能关联普通未退款收入账单"));
    }
    if income.aa_of_bill_id.is_some() {
        return Err(bad_request("该收入账单已挂钩到其他 AA 支出"));
    }

    let mut linked_bill_ids: Vec<i64> = computed_p
        .shares
        .iter()
        .filter_map(|s| s.bill_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if linked_bill_ids.is_empty() {
        linked_bill_ids = payload
            .settlement_bill_ids
            .iter()
            .map(|&(bid, _)| bid)
            .filter(|&bid| bid > 0)
            .collect();
    }
    let target_expense_id = if linked_bill_ids.len() == 1 {
        Some(linked_bill_ids[0])
    } else {
        linked_bill_ids.first().copied()
    };

    let transaction = state.db.begin().await.map_err(err500)?;
    let valid_target = if let Some(bid) = target_expense_id {
        if let Some(target) = bill::Entity::find_by_id(bid)
            .one(&transaction)
            .await
            .map_err(err500)?
        {
            if target.kind == "expense" && !target.is_private && target.refund_of_bill_id.is_none()
            {
                if !target.is_aa {
                    let mut active_t: bill::ActiveModel = target.into();
                    active_t.is_aa = Set(true);
                    active_t.update(&transaction).await.map_err(err500)?;
                }
                Some(bid)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let income_cents = crypto::decrypt_cents(&dek, &income.amount);
    let income_id = income.id;
    let mut active_income: bill::ActiveModel = income.into();
    active_income.aa_of_bill_id = Set(valid_target);
    active_income.update(&transaction).await.map_err(err500)?;

    let now = Utc::now().naive_utc();
    let mut active_p: aa_split_participant::ActiveModel = db_p.into();
    active_p.status = Set("confirmed".into());
    active_p.confirmed_at = Set(Some(now));
    active_p.confirmed_amount = Set(crypto::encrypt_cents(&dek, income_cents));
    active_p.confirmed_bill_ids = Set(serde_json::to_string(&vec![income_id]).map_err(err500)?);
    active_p.update(&transaction).await.map_err(err500)?;

    let remaining_unconfirmed = aa_split_participant::Entity::find()
        .filter(aa_split_participant::Column::SplitId.eq(id))
        .filter(aa_split_participant::Column::IsSelf.eq(false))
        .all(&transaction)
        .await
        .map_err(err500)?
        .into_iter()
        .any(|p| p.status != "confirmed");

    let mut active_split: aa_split::ActiveModel = split.into();
    active_split.status = Set(if remaining_unconfirmed {
        "open"
    } else {
        "settled"
    }
    .into());
    active_split.updated_at = Set(now);
    active_split.update(&transaction).await.map_err(err500)?;

    transaction.commit().await.map_err(err500)?;
    Ok(Redirect::to(&format!("/aa/{id}")))
}

pub async fn fx_quote(
    State(state): State<AppState>,
    Query(query): Query<FxQuoteQuery>,
) -> HandlerResult<Json<FxQuoteResponse>> {
    let from = query.from.trim().to_uppercase();
    let to = query.to.trim().to_uppercase();
    if !currency::valid(&from) || !currency::valid(&to) {
        return Err(bad_request("请选择支持的货币"));
    }
    let amount = parse_positive_cents(&query.amount, "金额")?;
    let today = Utc::now().date_naive();
    let date = if query.date.trim().is_empty() {
        today
    } else {
        NaiveDate::parse_from_str(query.date.trim(), "%Y-%m-%d")
            .map_err(|_| bad_request("日期格式不正确"))?
            .min(today)
    };
    if from == to {
        return Ok(Json(FxQuoteResponse {
            ok: true,
            settled_amount: super::fmt_cents(amount),
            settled_cents: amount,
            rate_text: String::new(),
        }));
    }
    let info = currency::rate_with_info(&state, &from, &to, date)
        .await
        .map_err(err500)?;
    let converted = (Decimal::new(amount, 2) * info.rate)
        .round_dp(2)
        .checked_mul(Decimal::from(100))
        .and_then(|d| d.to_i64())
        .ok_or_else(|| bad_request("折算金额超出范围"))?
        .max(1);
    Ok(Json(FxQuoteResponse {
        ok: true,
        settled_amount: super::fmt_cents(converted),
        settled_cents: converted,
        rate_text: format!(
            "1 {from} = {} {to}（{}）",
            info.rate.round_dp(6).normalize(),
            info.rate_date.format("%Y-%m-%d")
        ),
    }))
}
