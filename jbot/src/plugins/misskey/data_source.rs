use std::path::Path;

use jiff::Timestamp;
use serde_json::Value;
use tokio::fs;
use tracing::{error, info};
use wreq::Client;
use wreq::header;

use super::types::{ApiResult, Error, Note, NoteViewData};

const NOTE_VIEW_URL: &'static str = "https://misskey.io/api/notes/show";

pub async fn get_note(client: &Client, note_id: &str) -> Result<Note, Error> {
    let cache_dir = Path::new("cache/misskey/");
    if let Err(e) = fs::create_dir_all(cache_dir).await {
        error!("缓存文件夹创建失败: {e:?}");
    }

    let cache_file = cache_dir.join(&format!("{}.json", note_id));

    let result: ApiResult<Note> = if let Ok(text) = fs::read_to_string(&cache_file).await {
        info!("使用缓存: {}", cache_file.display());
        serde_json::from_str(&text)?
    } else {
        let data = NoteViewData { note_id };
        let auth = format!("Bearer {}", super::token().unwrap());

        let response = client
            .post(NOTE_VIEW_URL)
            .json(&data)
            .header(header::AUTHORIZATION, auth)
            .send()
            .await?;

        let res: Value = response.json().await?;
        let pretty = serde_json::to_string_pretty(&res)?;
        if let Err(e) = fs::write(&cache_file, &pretty).await {
            error!("缓存json文件失败: {e:?}");
        } else {
            info!("写入缓存: {}", cache_file.display());
        }
        serde_json::from_value(res)?
    };

    match result {
        ApiResult::Success(note) => Ok(note),
        ApiResult::Error { error } => {
            if error.code == "NO_SUCH_NOTE" {
                Err(Error::NotFound)
            } else {
                Err(Error::Api(error))
            }
        }
    }
}

pub fn parse_msg(note: &Note) -> String {
    let note_id = &note.id;
    let username = &note.user.username;
    let nickname = &note.user.name;
    let created_at = &note.created_at;

    let mut text = note.text.clone().unwrap_or_default();

    match created_at.parse::<Timestamp>() {
        Ok(at) => {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&at.strftime("%Y-%m-%d %H:%M:%S").to_string());
        }
        Err(e) => {
            error!("createdAt {} 解析失败: {e}", created_at);
        }
    }

    if !text.is_empty() {
        text = format!("\n<blockquote expandable>{text}</blockquote>");
    }

    format!(
        "\
<a href=\"https://misskey.io/notes/{note_id}\">{note_id}</a> | \
<a href=\"https://misskey.io/@{username}\">{nickname}</a> #Misskey{text}\
        "
    )
}
