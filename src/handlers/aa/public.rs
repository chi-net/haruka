use askama::Template;
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderName, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    Form,
};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serde::Deserialize;
use std::collections::HashMap;
use zeroize::Zeroizing;

use crate::{
    crypto,
    entity::{aa_split, aa_split_participant},
    AppState,
};

use super::{
    aa_code_lookup_hash, aa_share_key, decode_token, token_hash, PublicOpenParticipant,
    PublicOpenSnapshot, PublicParticipantSlice, PublicPaymentMethod,
};

type HandlerResult<T> = Result<T, (StatusCode, String)>;

fn err500(error: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

fn public_response(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex, nofollow, noarchive"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(
            "default-src 'none'; style-src 'self'; img-src 'self' data:; script-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    response
}

fn render_public<T: Template>(template: T) -> HandlerResult<Response> {
    let html = template.render().map_err(err500)?;
    Ok(public_response(Html(html).into_response()))
}

#[derive(Template)]
#[template(path = "shared_bill_unavailable.html")]
struct UnavailableTemplate {}

fn unavailable_response() -> HandlerResult<Response> {
    render_public(UnavailableTemplate {})
}

#[derive(Template)]
#[template(path = "aa_public_unlock.html")]
struct AaPublicUnlockTemplate {
    token: String,
    title: String,
    note: String,
    error: String,
}

struct OpenParticipantView {
    key: String,
    name: String,
    is_self: bool,
    amount_due: String,
    discount_note: String,
    status: String,
    items: Vec<super::PublicItemBreakdown>,
}

#[derive(Template)]
#[template(path = "aa_public_open.html")]
struct AaPublicOpenTemplate {
    token: String,
    title: String,
    note: String,
    total_amount: String,
    gross_total: String,
    coupon_summary: String,
    participants: Vec<OpenParticipantView>,
    payment_methods: Vec<PublicPaymentMethod>,
    selected_key: String,
    claimed_just_now: bool,
}

#[derive(Template)]
#[template(path = "aa_public_person.html")]
struct AaPublicPersonTemplate {
    token: String,
    password: String,
    slice: PublicParticipantSlice,
    status: String,
    claimed_just_now: bool,
}

#[derive(Default, Deserialize)]
pub struct OpenQuery {
    #[serde(default)]
    p: String,
    #[serde(default)]
    claimed: i32,
}

#[derive(Deserialize)]
pub struct UnlockForm {
    #[serde(default)]
    password: String,
}

#[derive(Deserialize)]
pub struct ClaimForm {
    participant_key: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    payment_method: String,
    #[serde(default)]
    claim_note: String,
}

async fn find_valid_split(
    state: &AppState,
    token: &str,
) -> HandlerResult<Option<(aa_split::Model, Zeroizing<Vec<u8>>)>> {
    let Some(token_bytes) = decode_token(token) else {
        return Ok(None);
    };
    let split = aa_split::Entity::find()
        .filter(aa_split::Column::TokenHash.eq(token_hash(token_bytes.as_slice())))
        .one(&state.db)
        .await
        .map_err(err500)?;
    let now = Utc::now().naive_utc();
    Ok(split
        .filter(|item| item.share_enabled && item.expires_at.is_none_or(|exp| exp > now))
        .map(|item| (item, token_bytes)))
}

fn decrypt_open_snapshot(
    split: &aa_split::Model,
    token_bytes: &[u8],
) -> Option<PublicOpenSnapshot> {
    let key = aa_share_key(token_bytes, "", &split.share_salt);
    let bytes = crypto::decrypt(&key, &split.public_snapshot)?;
    serde_json::from_slice(&bytes).ok()
}

pub async fn open(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Query(query): Query<OpenQuery>,
) -> HandlerResult<Response> {
    let Some((split, token_bytes)) = find_valid_split(&state, &token).await? else {
        return unavailable_response();
    };
    let Some(snapshot) = decrypt_open_snapshot(&split, token_bytes.as_slice()) else {
        return unavailable_response();
    };
    if split.require_password {
        return render_public(AaPublicUnlockTemplate {
            token,
            title: snapshot.title,
            note: snapshot.note,
            error: String::new(),
        });
    }

    let db_participants = aa_split_participant::Entity::find()
        .filter(aa_split_participant::Column::SplitId.eq(split.id))
        .all(&state.db)
        .await
        .map_err(err500)?;
    let status_by_key: HashMap<String, String> = db_participants
        .into_iter()
        .map(|p| (p.participant_key, p.status))
        .collect();

    let participants: Vec<OpenParticipantView> = snapshot
        .participants
        .into_iter()
        .map(|p: PublicOpenParticipant| {
            let status = status_by_key
                .get(&p.key)
                .cloned()
                .unwrap_or_else(|| if p.is_self { "self" } else { "unpaid" }.into());
            OpenParticipantView {
                key: p.key,
                name: p.name,
                is_self: p.is_self,
                amount_due: p.amount_due,
                discount_note: p.discount_note,
                status,
                items: p.items,
            }
        })
        .collect();

    let selected_key =
        if !query.p.is_empty() && participants.iter().any(|p| !p.is_self && p.key == query.p) {
            query.p
        } else if participants.iter().filter(|p| !p.is_self).count() == 1 {
            // 只有 1 位朋友需要付款时直接展开，一步都不多点。
            participants
                .iter()
                .find(|p| !p.is_self)
                .map(|p| p.key.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };

    render_public(AaPublicOpenTemplate {
        token,
        title: snapshot.title,
        note: snapshot.note,
        total_amount: snapshot.total_amount,
        gross_total: snapshot.gross_total,
        coupon_summary: snapshot.coupon_summary,
        participants,
        payment_methods: snapshot.payment_methods,
        selected_key,
        claimed_just_now: query.claimed == 1,
    })
}

pub async fn unlock(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Form(form): Form<UnlockForm>,
) -> HandlerResult<Response> {
    let Some((split, token_bytes)) = find_valid_split(&state, &token).await? else {
        return unavailable_response();
    };
    let Some(header_snapshot) = decrypt_open_snapshot(&split, token_bytes.as_slice()) else {
        return unavailable_response();
    };
    if !split.require_password {
        return Ok(public_response(
            Redirect::to(&format!("/aa/s/{token}")).into_response(),
        ));
    }
    let password = form.password.trim();
    if password.is_empty() {
        return render_public(AaPublicUnlockTemplate {
            token,
            title: header_snapshot.title,
            note: header_snapshot.note,
            error: "请输入查看密码".into(),
        });
    }
    let lookup = aa_code_lookup_hash(&split.share_salt, password);
    let matched = aa_split_participant::Entity::find()
        .filter(aa_split_participant::Column::SplitId.eq(split.id))
        .filter(aa_split_participant::Column::CodeHash.eq(lookup))
        .one(&state.db)
        .await
        .map_err(err500)?;
    let Some(participant) = matched else {
        return render_public(AaPublicUnlockTemplate {
            token,
            title: header_snapshot.title,
            note: header_snapshot.note,
            error: "密码不正确，请核对后重试".into(),
        });
    };
    let person_key = aa_share_key(token_bytes.as_slice(), password, &split.share_salt);
    let Some(bytes) = crypto::decrypt(&person_key, &participant.public_slice) else {
        return render_public(AaPublicUnlockTemplate {
            token,
            title: header_snapshot.title,
            note: header_snapshot.note,
            error: "密码不正确，请核对后重试".into(),
        });
    };
    let Ok(slice) = serde_json::from_slice::<PublicParticipantSlice>(&bytes) else {
        return unavailable_response();
    };
    render_public(AaPublicPersonTemplate {
        token,
        password: password.to_string(),
        slice,
        status: participant.status,
        claimed_just_now: false,
    })
}

pub async fn claim(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Form(form): Form<ClaimForm>,
) -> HandlerResult<Response> {
    let Some((split, token_bytes)) = find_valid_split(&state, &token).await? else {
        return unavailable_response();
    };
    let participant = aa_split_participant::Entity::find()
        .filter(aa_split_participant::Column::SplitId.eq(split.id))
        .filter(aa_split_participant::Column::ParticipantKey.eq(form.participant_key.trim()))
        .filter(aa_split_participant::Column::IsSelf.eq(false))
        .one(&state.db)
        .await
        .map_err(err500)?;
    let Some(participant) = participant else {
        return unavailable_response();
    };

    if split.require_password {
        let password = form.password.trim();
        let lookup = aa_code_lookup_hash(&split.share_salt, password);
        if participant.code_hash != lookup {
            return unavailable_response();
        }
    }

    let pm_name = form.payment_method.trim();
    let raw_note = form.claim_note.trim();
    let combined_note = match (pm_name.is_empty(), raw_note.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("支付方式：{pm_name}"),
        (true, false) => raw_note.to_string(),
        (false, false) => format!("支付方式：{pm_name} · {raw_note}"),
    };
    let claim_note_truncated: String = combined_note.chars().take(200).collect();
    let token_key = aa_share_key(token_bytes.as_slice(), "", &split.share_salt);

    let final_status = if participant.status == "unpaid" {
        let mut active: aa_split_participant::ActiveModel = participant.clone().into();
        active.status = Set("claimed".into());
        active.claimed_at = Set(Some(Utc::now().naive_utc()));
        if !claim_note_truncated.is_empty() {
            active.claim_note = Set(crypto::encrypt(&token_key, claim_note_truncated.as_bytes()));
        }
        active.update(&state.db).await.map_err(err500)?;
        "claimed".to_string()
    } else {
        participant.status.clone()
    };

    if !split.require_password {
        return Ok(public_response(
            Redirect::to(&format!(
                "/aa/s/{token}?p={}&claimed=1",
                form.participant_key.trim()
            ))
            .into_response(),
        ));
    }

    let password = form.password.trim();
    let person_key = aa_share_key(token_bytes.as_slice(), password, &split.share_salt);
    let Some(bytes) = crypto::decrypt(&person_key, &participant.public_slice) else {
        return unavailable_response();
    };
    let Ok(slice) = serde_json::from_slice::<PublicParticipantSlice>(&bytes) else {
        return unavailable_response();
    };
    render_public(AaPublicPersonTemplate {
        token,
        password: password.to_string(),
        slice,
        status: final_status,
        claimed_just_now: true,
    })
}
