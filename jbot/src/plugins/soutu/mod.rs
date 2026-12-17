mod buttons;

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use grammers_client::Client;
use grammers_client::media::Media;
use grammers_client::message::{Button, InputMessage, Message, ReplyMarkup};
use grammers_client::update::{CallbackQuery, Update};
use grammers_session::storages::SqliteSession;
use grammers_session::types::PeerRef;
use jbot_core::cache_dir;
use jbot_core::ffmpeg;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use tokio::fs;
use tracing::error;

pub use self::buttons::SoutuButton;

/// 文件大小限制: 10 MB
const FILE_SIZE_LIMIT: usize = 10 * 1024 * 1024;

/// 允许的文件扩展名
const ALLOW_EXTS: [&'static str; 10] = [
    "jpg", "jpeg", "png", "webp", "gif", "mp4", "mov", "mkv", "webm", "avi",
];

const CUSTOM_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'!')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'/')
    .remove(b':');

#[jbot_core::on_grouped_buttons]
fn on_grouped(messages: &[Arc<Message>]) -> Vec<Button> {
    let message = messages.first().unwrap();
    vec![SoutuButton::new(message.id())]
}

#[jbot_core::on_update]
async fn callback_handler(client: Client, update: Update, _session: Arc<SqliteSession>) {
    match update {
        Update::CallbackQuery(callback) => {
            let data = callback.data();

            if let Some(message_id) = SoutuButton::from_data(data) {
                return handle_soutu(callback, client, message_id).await;
            }
        }
        _ => {}
    }
}

async fn handle_soutu(callback: CallbackQuery, client: Client, message_id: i32) {
    let peer_id = callback.peer_id();
    let peer_ref = callback
        .peer_ref()
        .await
        .unwrap_or(None)
        .unwrap_or_else(|| peer_id.to_ambient_ref());

    match send_soutu(client, peer_ref, message_id).await {
        Ok(_) => {
            let _ = callback.answer().send().await;
        }
        Err(e) => {
            let _ = callback.answer().alert(e).send().await;
        }
    }
}

async fn send_soutu(
    client: Client,
    peer_ref: PeerRef,
    message_id: i32,
) -> Result<(), &'static str> {
    let messages = match client.get_messages_by_id(peer_ref, &[message_id]).await {
        Ok(messages) => messages,
        Err(e) => {
            error!("获取消息失败: {e}");
            return Err("媒体获取失败");
        }
    };

    let Some(Some(message)) = messages.first() else {
        return Ok(());
    };
    let Some(media) = message.media() else {
        return Ok(());
    };

    let (filename, ext) = match media {
        Media::Photo(ref photo) => (format!("{}.jpg", photo.id()), "jpg".to_string()),
        Media::Document(ref document) => {
            let Some(name) = document.name() else {
                return Err("媒体获取失败: 无文件名");
            };
            let Some(size) = document.size() else {
                return Err("媒体获取失败: 无文件大小");
            };
            if size > FILE_SIZE_LIMIT {
                return Err("媒体获取失败: 文件过大");
            }

            match name.rsplitn(2, '.').next() {
                Some(ext) => (
                    format!("{}.{}", document.id(), ext),
                    ext.to_ascii_lowercase(),
                ),
                None => {
                    error!(name, "媒体无扩展名");
                    return Err("媒体获取失败：无扩展名");
                }
            }
        }
        _ => {
            error!(?media, "不支持的媒体类型");
            return Err("不支持的媒体类型");
        }
    };
    let path = cache_dir().join(filename);

    let exist = match fs::try_exists(&path).await {
        Ok(exist) => exist,
        Err(_) => return Err("媒体下载失败"),
    };
    if !exist {
        match client.download_media(&media, &path).await {
            Ok(_) => {}
            Err(e) => {
                error!("媒体下载失败: {e}");
                return Err("媒体下载失败");
            }
        }
    };

    if !ALLOW_EXTS.contains(&ext.as_str()) {
        return Err("不支持的媒体");
    }

    let Ok(path) = get_image(&path, &ext).await else {
        return Err("媒体处理失败");
    };

    let url = match crate::plugins::hosting::get_url(&path).await {
        Ok(url) => url,
        Err(e) => {
            error!("获取外链失败: {e}");
            return Err("获取媒体外链失败");
        }
    };

    let url = utf8_percent_encode(&url, CUSTOM_ENCODE_SET).to_string();
    let reply_markup = build_soutu_buttons(&url);

    if let Err(e) = client
        .send_message(
            peer_ref,
            InputMessage::new()
                .text("请点击以下链接手动搜图")
                .reply_to(Some(message_id))
                .reply_markup(reply_markup),
        )
        .await
    {
        error!("消息发送失败: {e}");
        return Err("消息发送失败");
    }

    Ok(())
}

async fn get_image<'a>(path: &'a Path, ext: &str) -> Result<Cow<'a, Path>, ffmpeg::FFmpegError> {
    if matches!(ext, "jpg" | "jpeg" | "png" | "webp") {
        return Ok(Cow::Borrowed(path));
    }

    let output = path.with_extension("jpg");
    ffmpeg::FFmpeg::new()
        .arg("-v")
        .arg("error")
        .arg("-i")
        .arg(path)
        .arg("-frames:v")
        .arg("1")
        .arg("-y")
        .arg(&output)
        .run()
        .await?;

    Ok(Cow::Owned(output))
}

fn build_soutu_buttons(url: &str) -> ReplyMarkup {
    ReplyMarkup::from_buttons(&[
        vec![Button::url(
            "GoogleLens",
            format!("https://www.google.com/searchbyimage?client=app&udm=48&image_url={url}"),
        )],
        vec![
            Button::url(
                "Yandex.ru",
                format!("https://yandex.ru/images/search?url={url}&rpt=imageview"),
            ),
            Button::url(
                "Yandex.com (锁国区)",
                format!("https://yandex.com/images/search?url={url}&rpt=imageview"),
            ),
        ],
        vec![
            Button::url(
                "SauceNAO",
                format!("https://saucenao.com/search.php?url={url}"),
            ),
            Button::url("ascii2d", format!("https://ascii2d.net/search/url/{url}")),
            Button::url("WAIT (动画)", format!("https://trace.moe/?auto&url={url}")),
        ],
        vec![
            Button::url("IQDB", format!("http://iqdb.org/?url={url}")),
            Button::url("3D-IQDB", format!("http://3d.iqdb.org/?url={url}")),
            Button::url("TinEye", format!("https://tineye.com/search?url={url}")),
            Button::url(
                "Bing",
                format!("https://www.bing.com/images/search?q=imgurl:{url}&view=detailv2&iss=sbi"),
            ),
        ],
    ])
}
