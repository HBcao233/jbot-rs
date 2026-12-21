mod abogus;
mod buttons;
mod data_source;
mod types;

use std::sync::Arc;
use std::time::Duration;

use grammers_client::Client;
use grammers_client::media::{InputAudio, Uploaded};
use grammers_client::message::{InputMessage, Message, ReplyMarkup};
use grammers_client::update::{CallbackQuery, Update};
use grammers_session::storages::SqliteSession;
use grammers_session::types::{PeerKind, PeerRef};
use grammers_tl_types as tl;
use jbot_core::core::medias::{Media, Sender};
use jbot_core::curl::{get_client, stream_download};
use jbot_core::database as db;
use jbot_core::progress::Progress;
use regex::regex;
use tracing::{error, info, warn};
use wreq::header;
use wreq::redirect::Policy;

use self::buttons::GetWatermarkVideoButton;
use self::data_source::{get_aweme_detail, parse_msg};

const HELP: &str = "Bilibili 解析。用法: /bili <url>";

#[jbot_core::on_new_message]
async fn handler(client: Client, message: Arc<Message>) {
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

    let re = regex!(
        r"(?:https?://)?(?:www\.|so\.)?(?:ies)?douyin\.com/(?:.*?video/|(?:share/)?(?:note|slides)/|.*?modal_id=|.*?actv_aid=)?([0-9]{12,20})"
    );
    let short_re = regex!(r"(?:https?://)?v\.douyin\.com/([0-9a-zA-Z_-]{5,14})");

    let msg_id = message.id();
    let mut text = message.text().to_string();
    let starts_with_command = text.starts_with("/douyin");

    let mut short_matched = false;
    if let Some(caps) = short_re.captures(&text) {
        let (_, [short_id]) = caps.extract();
        info!("v.douyin.com: {short_id}");
        let url = format!("https://v.douyin.com/{}", short_id);
        let wreq_client = get_client().build().unwrap();
        let response = match wreq_client.get(url).send().await {
            Ok(r) => r,
            Err(e) => {
                error!("v.douyin.com 请求失败: {e}");
                if let Err(e) = message.reply("短链解析失败").await {
                    error!("消息发送失败: {e}");
                }
                return;
            }
        };
        if let Some(location) = response
            .headers()
            .get("location")
            .and_then(|l| l.to_str().ok())
        {
            text = location.to_string();
            short_matched = true;
        } else {
            if let Err(e) = message.reply("短链解析失败").await {
                error!("消息发送失败: {e}");
            }
            return;
        }
    }

    let mut matched = false;
    if let Some(caps) = re.captures(&text) {
        let (_, [aid]) = caps.extract();
        info!("input: {aid}");

        if short_matched {
            let _ = message
                .reply(format!("https://www.douyin.com/video/{aid}"))
                .await;
        }

        matched = true;
        match DouyinSender::create(client.clone(), peer_ref, Some(msg_id), aid).await {
            Ok(sender) => sender.run().await,
            Err(e) => error!("Failed to create DouyinSender: {e}"),
        };
    }

    if !matched && starts_with_command {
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
            if let Some(aweme_id) = GetWatermarkVideoButton::from_data(data) {
                return handle_get_watermark_video(client, callback, &aweme_id).await;
            }
        }
        _ => {}
    }
}

async fn handle_get_watermark_video(client: Client, callback: CallbackQuery, aweme_id: &str) {
    let peer_id = callback.peer_id();
    let peer_ref = callback
        .peer_ref()
        .await
        .unwrap_or(None)
        .unwrap_or_else(|| peer_id.to_ambient_ref());
    let msg_id = match &callback.raw {
        tl::enums::Update::BotCallbackQuery(update) => Some(update.msg_id),
        _ => None,
    };

    let sender = match DouyinSender::create(client.clone(), peer_ref, msg_id, aweme_id).await {
        Ok(sender) => sender,
        Err(e) => {
            error!("Failed to create DouyinSender: {e}");
            if let Err(e) = callback.answer().alert("获取失败").send().await {
                warn!("按钮应答失败: {e}");
            }
            return;
        }
    };
    if let Err(e) = callback.answer().send().await {
        warn!("按钮应答失败: {e}");
    }

    sender.run_send_watermark_video().await;
}

struct DouyinSender {
    sender: Sender,
    aid: String,
}

impl DouyinSender {
    pub async fn create(
        client: Client,
        peer_ref: PeerRef,
        reply_to: Option<i32>,
        aid: &str,
    ) -> anyhow::Result<Self> {
        let prefix = format!("[douyin/{aid}]");
        let mid = client
            .send_message(
                peer_ref,
                InputMessage::new()
                    .text(format!("{prefix} 请等待..."))
                    .reply_to(reply_to),
            )
            .await?;
        let bar = Progress::builder(mid).build();

        let mut headers = header::HeaderMap::new();
        let referer = "https://www.douyin.com/";
        headers.insert(header::REFERER, referer.parse().unwrap());
        let wreq_client = get_client()
            .default_headers(headers)
            .redirect(Policy::limited(5))
            .build()?;

        Ok(Self {
            sender: Sender {
                client,
                peer_ref,
                reply_to,
                msg: String::new(),
                bar,
                wreq_client,
                log_prefix: prefix,
            },
            aid: aid.to_string(),
        })
    }

    async fn get_detail(&mut self) -> Option<types::AwemeDetail> {
        let detail = match get_aweme_detail(&self.sender.wreq_client, &self.aid).await {
            Ok(d) => d,
            Err(e) => {
                error!("{} 获取 Aweme 失败: {e}", self.sender.log_prefix);
                return None;
            }
        };
        self.sender.msg = parse_msg(&detail);

        Some(detail)
    }

    pub async fn run(mut self) {
        let detail = match self.get_detail().await {
            Some(detail) => detail,
            None => {
                self.sender
                    .bar
                    .edit(format!("{} 信息获取失败", self.sender.log_prefix));
                return;
            }
        };

        if let Some(images) = detail.images {
            self.send_images(&images).await;

            self.sender.bar.rebuild(self.sender.client.clone());

            if let Some(ref music) = detail.music {
                self.send_music(music, &detail.video).await
            }
        } else if let Some(ref video) = detail.video {
            self.send_play_video(video).await;
        }

        if let Ok(mid) = self.sender.bar.finish().await {
            let _ = mid.delete().await;
        }
    }

    pub async fn run_send_watermark_video(mut self) {
        let detail = match self.get_detail().await {
            Some(detail) => detail,
            None => {
                self.sender
                    .bar
                    .edit(format!("{} 信息获取失败", self.sender.log_prefix));
                return;
            }
        };
        let Some(ref video) = detail.video else {
            return;
        };

        if let Some(ref download_addr) = video.download_addr
            && let Some(url) = download_addr.url_list.last()
        {
            let key = format!("douyin_{}_down", self.aid);

            let media = Media::mp4(
                &key,
                url,
                video.origin_cover.url_list.last().map(|s| s.as_str()),
            );
            self.sender.send(vec![media], |_| None).await;
        }

        if let Ok(mid) = self.sender.bar.finish().await {
            let _ = mid.delete().await;
        }
    }

    async fn send_play_video(&self, video: &types::Video) {
        let key = format!("douyin_{}_play", self.aid);
        let url = video.play_addr.url_list.last().unwrap();
        let media = Media::mp4(
            &key,
            url,
            video.origin_cover.url_list.last().map(|s| s.as_str()),
        );
        self.sender
            .send(vec![media], |_| {
                Some(ReplyMarkup::from_buttons_row(&[
                    GetWatermarkVideoButton::new(&self.aid),
                ]))
            })
            .await;
    }

    async fn send_images(&self, images: &[types::Image]) {
        let medias = images
            .iter()
            .enumerate()
            .map(|(index, image)| {
                let key = match image.video {
                    None => format!("douyin_image_{}_p{}", self.aid, index),
                    Some(_) => format!("douyin_image_video_{}_p{}", self.aid, index),
                };
                if let Some(ref video) = image.video {
                    Media::mp4(
                        &key,
                        video.play_addr.url_list.last().unwrap(),
                        video.cover.url_list.last().map(|s| s.as_str()),
                    )
                } else {
                    Media::jpg(&key, image.url_list.last().unwrap())
                }
            })
            .collect();
        self.sender.send(medias, |_| None).await;
    }

    async fn upload_cover(&self, cover: &types::Addr, key: &str) -> Option<Uploaded> {
        let Some(cover_url) = cover.url_list.last() else {
            return None;
        };

        let file_name = format!("{key}_cover.jpg");
        match stream_download(&self.sender.wreq_client, cover_url, &file_name, &[]).await {
            Ok(path) => match self.sender.client.upload_file(path).await {
                Ok(uploaded) => Some(uploaded),
                Err(e) => {
                    warn!("上传 cover {file_name} 失败: {e}");
                    None
                }
            },
            Err(e) => {
                warn!("下载 cover {file_name} 失败: {e}");
                None
            }
        }
    }

    async fn send_music(&self, music: &types::Music, video: &Option<types::Video>) {
        let key = format!("douyin_music_{}", self.aid);
        let thumb = self.upload_cover(&music.cover_thumb, &key).await;

        let url = match music.play_url.url_list.last() {
            Some(url) => url,
            None => match video {
                Some(video) if let Some(url) = video.play_addr.url_list.last() => url,
                _ => {
                    let tip = format!("{} {}", self.sender.log_prefix, music.offline_desc);
                    error!("{tip}");
                    self.sender.bar.edit(tip);
                    return;
                }
            },
        };
        let name = format!("{key}.mp3");

        self.sender
            .bar
            .set_prefix(&format!("{} 下载音乐中...", self.sender.log_prefix));
        let path = match stream_download(&self.sender.wreq_client, url, &name, &[]).await {
            Ok(path) => path,
            Err(e) => {
                let tip = format!("{} 音乐下载失败: {e}", self.sender.log_prefix);
                error!("{tip}");
                self.sender.bar.edit(tip);
                return;
            }
        };

        let p = format!("{} 上传音乐中...", self.sender.log_prefix);
        info!("{p}");
        let uploaded = match self.sender.client.upload_file(path).await {
            Ok(u) => u,
            Err(_) => {
                let tip = format!("{} 上传音乐失败", self.sender.log_prefix);
                error!("{tip}");
                self.sender.bar.edit(&tip);
                return;
            }
        };

        let media = InputAudio::new(uploaded)
            .thumb(thumb)
            .mime_type("audio/mp3")
            .duration(Duration::from_millis(music.duration as u64))
            .title(Some(music.title.clone()))
            .performer(Some(music.author.clone()));

        let Some(message) = self
            .sender
            .reply(InputMessage::new().html(&self.sender.msg).media(media))
            .await
        else {
            return;
        };

        match db::insert_from_message(&message, Some(&key)).await {
            Ok(_) => {
                info!("添加缓存音频: {key}");
            }
            Err(e) => {
                error!("添加缓存音频 {key} 失败: {e}");
            }
        }
    }
}
