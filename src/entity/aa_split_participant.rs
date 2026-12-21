use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aa_split_participants")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub split_id: i64,
    /// 单内稳定参与人键（如 "self"、"p1"、"p2"）。
    pub participant_key: String,
    pub is_self: bool,
    /// 密码模式下用于 O(N) 匹配参与人的 SHA-256(context || share_salt || code)。
    pub code_hash: Vec<u8>,
    /// 密码模式下以 Argon2id(token || code, share_salt) 加密的个人明细与收款方式快照。
    pub public_slice: String,
    /// "self" | "unpaid" | "claimed" | "confirmed"
    pub status: String,
    /// 对方在公开页点击「我已付款」的 UTC 时间。
    pub claimed_at: Option<DateTime>,
    /// 对方填写的付款备注/方式，使用 URL 令牌派生密钥加密（锁定期间也能安全提交）。
    pub claim_note: String,
    /// 账主确认入账的 UTC 时间。
    pub confirmed_at: Option<DateTime>,
    /// 账主实际确认入账金额（分），DEK 加密。
    pub confirmed_amount: String,
    /// 确认入账时生成或关联的收入账单 ID JSON 数组（如 "[101,102]"）。
    pub confirmed_bill_ids: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::aa_split::Entity",
        from = "Column::SplitId",
        to = "super::aa_split::Column::Id",
        on_delete = "Cascade"
    )]
    AaSplit,
}

impl Related<super::aa_split::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::AaSplit.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
