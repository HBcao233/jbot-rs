use serde::{Deserialize, Serialize};
use wreq::header;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 无效的请求头
    #[error("无效的请求头")]
    InvalidHeaderValue(#[from] header::InvalidHeaderValue),

    #[error("HTTP 请求失败: {0}")]
    Http(#[from] wreq::Error),

    #[error("JSON 解析失败: {0}")]
    Json(#[from] serde_json::Error),

    #[error("笔记不存在")]
    NotFound, // code: "NO_SUCH_NOTE"

    #[error("API 错误")]
    Api(ApiError),
}

#[derive(Debug, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum ApiResult<T> {
    Success(T),
    Error { error: ApiError },
}

#[derive(Serialize)]
pub struct NoteViewData<'a> {
    #[serde(rename = "noteId")]
    pub note_id: &'a str,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub struct Note {
    /// noteId
    pub id: String,
    /// 创建日期, 格式: YYYY-mm-DDTHH:MM:SS.000Z (RFC 3339 / ISO 8601 UTC 時間戳)
    #[serde(rename = "createdAt")]
    pub created_at: String,
    /// note text content
    pub text: Option<String>,
    /// note medias
    pub files: Vec<File>,
    /// the owner of note
    pub user: User,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub struct User {
    pub id: String,
    pub name: String,
    pub username: String,
    // host: Option<String>,
    // avatarUrl: String,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub struct File {
    /// file id
    pub id: String,
    /// md5
    pub md5: String,
    /// 文件名
    pub name: String,
    /// 是否是敏感内容
    #[serde(rename = "isSensitive")]
    pub is_sensitive: bool,
    /// MIME type
    pub r#type: String,
    /// url
    pub url: String,
    /// thumbnailUrl
    #[serde(rename = "thumbnailUrl")]
    pub thumbnail_url: String,
    /// 文件大小
    pub size: u64,
    /// 属性
    pub properties: Option<Properties>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub struct Properties {
    pub width: u32,
    pub height: u32,
}
