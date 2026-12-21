use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aa_splits")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// 完整可编辑 AA 结算单 JSON（标题、明细、折算、参与人、口令、所选收款方式），DEK 加密。
    pub payload: String,
    /// 关联的源账单 ID 列表（",1,2,3," 格式，明文，用于隐私切换时自动撤销公开分享）。
    pub source_bill_ids: String,
    /// 是否开启公开收款链接。
    pub share_enabled: bool,
    /// false = 平摊小单免密模式（点选自己名字直接看应付）；true = 按人密码模式。
    pub require_password: bool,
    /// 公开令牌的 SHA-256 哈希，用于公开路径检索。
    pub token_hash: Option<Vec<u8>>,
    /// URL 令牌原文，DEK 加密，供已解锁账主复制链接。
    pub token: String,
    /// 公开快照派生密钥用的 16 字节随机盐。
    pub share_salt: Vec<u8>,
    /// 令牌派生密钥加密的公开快照（免密模式含全部公开明细与收款方式；密码模式仅含标题与模式）。
    pub public_snapshot: String,
    /// 公开链接有效期（UTC，None 表示不过期）。
    pub expires_at: Option<DateTime>,
    /// "open" | "settled"
    pub status: String,
    pub created_at: DateTime,
    pub updated_at: DateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
