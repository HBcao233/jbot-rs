mod buttons;
mod data_source;
mod tweet;

use std::borrow::Cow;
use std::env;
use std::fmt::Write;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context;
use grammers_client::Client;
use grammers_client::media::{InputMedia, InputVideo, Uploaded};
use grammers_client::message::{InputMessage, Message, ReplyMarkup};
#[cfg(feature = "spoiler")]
use grammers_client::message::Button;
use grammers_client::update::{CallbackQuery, Update};
use grammers_session::storages::SqliteSession;
use grammers_session::types::{PeerKind, PeerRef};
use grammers_tl_types as tl;
use jbot_core::curl::{get_client, stream_download};
use jbot_core::database as db;
use jbot_core::ffmpeg;
use jbot_core::progress::{Progress, ProgressStyle};
use regex::regex;
use tracing::{error, info, trace, warn};

use self::buttons::{GetOriginalButton, SwitchBriefButton};
use self::data_source::{get_tweet, parse_msg};
use self::tweet as types;
#[cfg(feature = "spoiler")]
use crate::plugins::spoiler::SwitchSpoilerButton;

const TWITTER_MAX_MEDIAS_COUNT: usize = 20;
const HELP: &'static str = r#"推特解析，支持批量解析多条链接。
用法: /tid <url/tid> [url2 url3...]"#;

static CSRF_TOKEN: OnceLock<String> = OnceLock::new();
static AUTH_TOKEN: OnceLock<String> = OnceLock::new();

#[jbot_core::on_setup]
fn setup() -> anyhow::Result<()> {
    let csrf_token = env::var("twitter_csrf_token")
        .context("environment variable \"twitter_csrf_token\" not found")?;
    let auth_token = env::var("twitter_auth_token")
        .context("environment variable \"twitter_auth_token\" not found")?;
    let _ = CSRF_TOKEN.set(csrf_token);
    let _ = AUTH_TOKEN.set(auth_token);
    Ok(())
}

#[jbot_core::on_new_message]
async fn new_message_handler(client: Client, message: Arc<Message>) {
    if message.outgoing() {
        return;
    }

    let peer_id = message.peer_id();
    if peer_id.kind() != PeerKind::User {
        return;
    }

    let peer_ref = message
        .peer_ref()
        .await
        .ok()
        .and_then(|x| x)
        .unwrap_or_else(|| peer_id.to_ambient_ref());

    let msg_id = message.id();
    let text = message.text();
    let mut matched = false;
    for (_, [tid]) in
        regex!(r"(?:https?://)?[a-z]*?(?:twitter|x)\.com/[a-zA-Z0-9_]+/status/(\d{13,20})")
            .captures_iter(text)
            .map(|c| c.extract())
    {
        matched = true;

        let tid: u64 = tid.parse().unwrap();
        let sender = match TwitterSender::create(
            client.clone(),
            peer_ref,
            Some(msg_id),
            tid,
            Options {
                original: false,
                brief: false,
            },
        )
        .await
        {
            Ok(sender) => sender,
            Err(e) => {
                error!("创建 TwitterSender 失败: {e}");
                return;
            }
        };
        sender.run().await;
    }

    if !matched && text.starts_with("/tid") {
        for (_, [tid]) in regex!(r"(\d{13,20})")
            .captures_iter(text)
            .map(|c| c.extract())
        {
            matched = true;

            let tid: u64 = tid.parse().unwrap();
            let sender = match TwitterSender::create(
                client.clone(),
                peer_ref,
                Some(msg_id),
                tid,
                Options {
                    original: false,
                    brief: false,
                },
            )
            .await
            {
                Ok(sender) => sender,
                Err(e) => {
                    error!("创建 TwitterSender 失败: {e}");
                    return;
                }
            };
            sender.run().await;
        }
    }

    if !matched && text.starts_with("/tid") {
        if let Err(e) = client
            .send_message(
                peer_ref,
                InputMessage::new().text(HELP).reply_to(Some(msg_id)),
            )
            .await
        {
            error!("发送帮助信息失败: {e:?}");
        }
    }
}

#[jbot_core::on_update]
async fn callback_handler(client: Client, update: Update, _session: Arc<SqliteSession>) {
    match update {
        Update::CallbackQuery(callback) => {
            let data = callback.data();
            if let Some(tid) = GetOriginalButton::from_data(data) {
                return handle_original(client, callback, tid).await;
            }
            if let Some((tid, brief, msg_id)) = SwitchBriefButton::from_data(data) {
                return handle_switch_brief(client, callback, tid, brief, msg_id).await;
            }
        }
        _ => {}
    }
}

async fn handle_original(client: Client, callback: CallbackQuery, tid: u64) {
    info!("[send_original] tid: {}", &tid);

    let peer_id = callback.peer_id();
    let peer_ref = callback
        .peer_ref()
        .await
        .ok()
        .and_then(|x| x)
        .unwrap_or_else(|| peer_id.to_ambient_ref());
    let _ = callback.answer().send().await;
    let msg_id = match &callback.raw {
        tl::enums::Update::BotCallbackQuery(update) => Some(update.msg_id),
        _ => None,
    };

    let sender = match TwitterSender::create(
        client.clone(),
        peer_ref,
        msg_id,
        tid,
        Options {
            original: true,
            brief: false,
        },
    )
    .await
    {
        Ok(sender) => sender,
        Err(e) => {
            error!("创建 TwitterSender 失败: {e}");
            return;
        }
    };
    sender.run().await;
}

async fn handle_switch_brief(
    client: Client,
    callback: CallbackQuery,
    tid: u64,
    brief: bool,
    msg_id: i32,
) {
    let peer_id = callback.peer_id();
    let peer_ref = callback
        .peer_ref()
        .await
        .ok()
        .and_then(|x| x)
        .unwrap_or_else(|| peer_id.to_ambient_ref());

    let prefix = format!("[{tid}]");
    let Ok(wreq_client) = get_client().build() else {
        error!("wreq::Client 初始化失败");
        return;
    };

    let tweet = match get_tweet(&wreq_client, tid).await {
        Ok(tweet) => tweet,
        Err(e) => {
            error!("{} 获取tweet失败: {e}", prefix);
            let _ = callback
                .answer()
                .edit(&format!("{} 获取推特信息失败", prefix))
                .await;
            return;
        }
    };

    let msg = parse_msg(&tweet, brief);
    if let Err(e) = client
        .edit_message(peer_ref, msg_id, InputMessage::new().html(&msg))
        .await
    {
        error!("编辑消息失败: {e}");
    }

    #[cfg(feature = "spoiler")]
    if let tl::enums::Update::BotCallbackQuery(update) = &callback.raw
        && let Ok(messages) = client.get_messages_by_id(peer_ref, &[update.msg_id]).await
        && let Some(message) = messages.first().unwrap()
        && let Some(reply_markup) = message.reply_markup()
        && let tl::enums::ReplyMarkup::ReplyInlineMarkup(inline) = reply_markup
    {
        let rows: Vec<Vec<Button>> = inline
            .rows
            .into_iter()
            .map(|row| {
                let tl::enums::KeyboardInlineButtonRow::Row(row) = row;
                row.buttons
                    .into_iter()
                    .map(|button| {
                        if let tl::enums::KeyboardInlineButton::Button(btn) = &button
                            && let tl::enums::InlineButtonType::Callback(callback) = &btn.r#type
                            && callback.data.starts_with(&SwitchBriefButton::ID)
                        {
                            SwitchBriefButton::new(tid, !brief, msg_id)
                        } else {
                            Button { raw: button }
                        }
                    })
                    .collect()
            })
            .collect();

        let reply_markup = ReplyMarkup::from_buttons(&rows);

        let _ = callback
            .answer()
            .edit(InputMessage::new().reply_markup(reply_markup))
            .await;
    }
}


fn complete_buttons(
    tid: u64,
    #[allow(unused_variables)] spoiler: bool,
    brief: bool,
    message_ids: &[i32],
) -> ReplyMarkup {
    ReplyMarkup::from_buttons_row(&[
        #[cfg(feature = "spoiler")]
        SwitchSpoilerButton::new(true, spoiler, message_ids),
        GetOriginalButton::new(tid),
        SwitchBriefButton::new(tid, brief, *message_ids.first().unwrap()),
    ])
}

#[derive(Default)]
struct Options {
    original: bool,
    brief: bool,
}

struct TwitterSender {
    client: Client,
    peer_ref: PeerRef,
    reply_to: Option<i32>,
    tid: u64,
    options: Options,
    prefix: String,
    msg: String,
    bar: Progress,
    wreq_client: wreq::Client,
    headers: Vec<(&'static str, String)>,
}

impl TwitterSender {
    pub async fn create(
        client: Client,
        peer_ref: PeerRef,
        reply_to: Option<i32>,
        tid: u64,
        options: Options,
    ) -> anyhow::Result<Self> {
        info!("tid: {tid}");

        let prefix = format!("[{tid}]");
        let mid = client
            .send_message(
                peer_ref,
                InputMessage::new()
                    .text(format!("{prefix} 请等待..."))
                    .reply_to(reply_to),
            )
            .await?;
        let bar = Progress::builder(mid)
            .style(ProgressStyle::Plain)
            .prefix(&format!("{prefix} 媒体下载中"))
            .build();
        let wreq_client = get_client().build()?;
        let headers = vec![("referer", format!("https://x.com/i/status/{tid}"))];

        Ok(Self {
            client,
            peer_ref,
            reply_to,
            tid,
            options,
            prefix,
            msg: String::new(),
            bar,
            wreq_client,
            headers,
        })
    }

    pub async fn run(mut self) {
        let tweet = match get_tweet(&self.wreq_client, self.tid).await {
            Ok(tweet) => tweet,
            Err(e) => {
                error!("{} 获取tweet失败: {e}", self.prefix);
                if let Ok(mid) = self.bar.finish().await {
                    let _ = mid.edit(&format!("{} 获取推特信息失败", self.prefix)).await;
                }
                return;
            }
        };
        self.msg = parse_msg(&tweet, self.options.brief);

        self.send_twitter(&tweet.entities).await;

        if let Ok(mid) = self.bar.finish().await {
            let _ = mid.delete().await;
        }
    }

    async fn reply(&self, message: impl Into<InputMessage>) -> Option<Message> {
        match self
            .client
            .send_message(self.peer_ref, message.into().reply_to(self.reply_to))
            .await
        {
            Ok(message) => Some(message),
            Err(e) => {
                error!("{} 回复消息失败: {e}", self.prefix);
                None
            }
        }
    }

    fn media_key(&self, human_index: usize) -> String {
        if self.options.original {
            format!("{}_{}_original", self.tid, human_index)
        } else {
            format!("{}_{}", self.tid, human_index)
        }
    }

    async fn send_twitter(&self, entities: &types::Entities) {
        const BATCH_SIZE: usize = 10;

        let Some(entities) = &entities.media else {
            let _ = self.reply(InputMessage::new().html(&self.msg)).await;
            return;
        };

        let mut medias = Vec::with_capacity(TWITTER_MAX_MEDIAS_COUNT);
        let count = entities.len();
        let mut sent_count = 0;
        self.bar.set_total(count);

        for (index, media) in entities.into_iter().enumerate() {
            let human_index = index + 1;
            let key = self.media_key(human_index);
            let cache = db::get_media(&key).await.unwrap();

            let mut input_media = if let Some(input_media) = cache {
                trace!("使用已发送过的媒体: {key}");
                InputMedia::new().media(input_media)
            } else if let Some(input_media) = self.resolve_media(index, &media, &key).await {
                input_media
            } else {
                return;
            };

            if medias.len() == 0 {
                let mut text = Cow::Borrowed(self.msg.as_str());
                if count > 10 {
                    write!(
                        text.to_mut(),
                        "\n{} ~ {} / {}",
                        index + 1,
                        (index + 10).min(count),
                        count,
                    )
                    .unwrap();
                }
                input_media = input_media.html(text).reply_to(self.reply_to);
            }
            medias.push(input_media);

            if medias.len() >= BATCH_SIZE || index == count - 1 {
                let chunk = std::mem::take(&mut medias);
                let chunk_size = chunk.len();

                let messages = match self.client.send_album(self.peer_ref, chunk).await {
                    Ok(messages) => messages,
                    Err(e) => {
                        let tip = format!("{} 媒体发送失败", self.prefix);
                        error!("{tip}: {e:?}");
                        let _ = self.reply(&tip).await;
                        return;
                    }
                };

                for (i, message) in messages.iter().enumerate() {
                    let key = self.media_key(sent_count + i + 1);
                    if let Some(m) = message {
                        match db::insert_from_message(&m, Some(&key)).await {
                            Ok(_) => {
                                trace!("添加缓存媒体: {key}");
                            }
                            Err(e) => {
                                error!("添加缓存媒体 {key} 失败: {e}");
                            }
                        }
                    }
                }

                let message_ids: Vec<i32> =
                    messages.iter().map(|m| m.as_ref().unwrap().id()).collect();
                let reply_markup =
                    complete_buttons(self.tid, false, !self.options.brief, &message_ids);
                let _ = self
                    .reply(
                        InputMessage::new()
                            .text(format!("{} 解析完成", self.prefix))
                            .reply_markup(reply_markup),
                    )
                    .await;

                sent_count += chunk_size;

                self.bar.rebuild(self.client.clone());
            }
        }
    }

    async fn resolve_media(
        &self,
        index: usize,
        media: &types::MediaEntity,
        key: &str,
    ) -> Option<InputMedia> {
        self.bar.set_prefix(&format!("{} 媒体下载中", self.prefix));
        self.bar.update(index + 1, None);

        let Some(media) = Media::new(media, &self.prefix) else {
            let _ = self
                .reply(&format!("{} 暂不支持的媒体类型", self.prefix))
                .await;
            return None;
        };

        let url = media.url();
        let ext = media.ext();
        let name = format!("{key}.{ext}");
        let path = match stream_download(&self.wreq_client, &url, &name, &self.headers).await {
            Ok(path) => path,
            Err(e) => {
                let tip = format!("{} 媒体 {} 下载失败", self.prefix, index + 1);
                error!("{tip}: {e}");
                let _ = self.reply(&tip).await;
                return None;
            }
        };

        let uploaded = match self.client.upload_file(&path).await {
            Ok(uploaded) => uploaded,
            Err(e) => {
                let tip = format!("{} 媒体 {} 上传失败", self.prefix, index + 1);
                error!("{tip}: {e}");
                let _ = self.reply(&tip).await;
                return None;
            }
        };

        Some(media.build_media(self, &path, uploaded, key).await)
    }
}

enum Media<'a> {
    Photo {
        url: String,
    },
    Video {
        url: &'a str,
        thumb_url: &'a str,
        width: i32,
        height: i32,
        video_info: &'a types::VideoInfo,
    },
}

impl<'a> Media<'a> {
    pub fn new(media: &'a types::MediaEntity, prefix: &str) -> Option<Self> {
        match media.r#type.as_str() {
            "photo" => {
                let url = &media.media_url_https;
                let url = if url.contains('?') {
                    format!("{}&name=orig", url)
                } else {
                    format!("{}?name=orig", url)
                };

                Some(Self::Photo { url })
            }
            "video" | "animated_gif" => {
                let Some(video_info) = &media.video_info else {
                    error!("type={} 但 video_info 为空", media.r#type);
                    return None;
                };
                let video = &video_info.variants.iter().max_by_key(|v| {
                    if v.content_type == "video/mp4" {
                        v.bitrate.unwrap_or(0)
                    } else {
                        0
                    }
                })?;
                info!(
                    "{} use video bitrate: {}",
                    prefix,
                    video.bitrate.unwrap_or(0)
                );

                Some(Self::Video {
                    url: &video.url,
                    thumb_url: &media.media_url_https,
                    width: media.original_info.width,
                    height: media.original_info.height,
                    video_info: &video_info,
                })
            }
            _ => None,
        }
    }

    pub fn ext(&self) -> &'static str {
        match self {
            Self::Photo { .. } => "jpg",
            Self::Video { .. } => "mp4",
        }
    }

    pub fn url(&self) -> &str {
        match self {
            Self::Photo { url } => url,
            Self::Video { url, .. } => url,
        }
    }

    pub async fn build_media(
        self,
        sender: &TwitterSender,
        path: &PathBuf,
        uploaded: Uploaded,
        key: &str,
    ) -> InputMedia {
        if sender.options.original {
            InputMedia::new().document(uploaded)
        } else {
            match self {
                Self::Photo { .. } => InputMedia::new().mime_type("image/jpeg").photo(uploaded),
                Self::Video {
                    thumb_url,
                    width,
                    height,
                    video_info,
                    ..
                } => {
                    let thumb_url = if thumb_url.contains('?') {
                        format!("{}&name=orig", thumb_url)
                    } else {
                        format!("{}?name=orig", thumb_url)
                    };
                    let thumb_name = format!("{key}_thumb.jpg");
                    let thumb = match stream_download(
                        &sender.wreq_client,
                        &thumb_url,
                        &thumb_name,
                        &sender.headers,
                    )
                    .await
                    {
                        Ok(path) => match sender.client.upload_file(path).await {
                            Ok(uploaded) => Some(uploaded),
                            Err(e) => {
                                warn!("上传 {thumb_name} 失败: {e}");
                                None
                            }
                        },
                        Err(e) => {
                            warn!("下载 {thumb_name} 失败: {e}");
                            None
                        }
                    };

                    let duration = if let Some(millis) = video_info.duration_millis {
                        Duration::from_millis(millis.into())
                    } else {
                        match ffmpeg::get_duration(&path).await {
                            Ok(Some(duration)) => duration,
                            Ok(None) => {
                                warn!("获取视频 ({}) 时长失败", path.display());
                                Duration::ZERO
                            }
                            Err(e) => {
                                warn!("获取视频 ({}) 时长失败: {e}", path.display());
                                Duration::ZERO
                            }
                        }
                    };

                    InputMedia::new().media(
                        InputVideo::new(uploaded)
                            .thumb(thumb)
                            .mime_type("video/mp4")
                            .supports_streaming(true)
                            .duration(duration)
                            .size(width, height),
                    )
                }
            }
        }
    }
}
