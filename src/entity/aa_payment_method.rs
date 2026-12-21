use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aa_payment_methods")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// 显示名称（如「微信」「微信商家」「FPS」），DEK 加密。
    pub name: String,
    /// 纯文本收款信息或补充说明（如 FPS ID、户名卡号、手机号），DEK 加密。
    pub detail_text: String,
    /// 收款码图片 MIME（"" / "image/png" / "image/jpeg" / "image/webp"）。
    pub qr_mime: String,
    /// 收款码图片内容（base64 字节串），DEK 加密；无图片时为空串。
    pub qr_image: String,
    /// 可选默认入账账户 ID（多个收款方式可指向同一账户，如微信与微信商家）。
    pub default_account_id: Option<i64>,
    /// 新建 AA 结算单时是否默认勾选展示。
    pub is_default: bool,
    pub created_at: DateTime,
    pub updated_at: DateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
