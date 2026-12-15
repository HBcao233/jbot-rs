mod abogus;
mod buttons;
mod data_source;
mod types;

use std::sync::Arc;
use std::time::Duration;

use grammers_client::Client;
use grammers_client::media::{InputAudio, InputMedia, InputVideo, Uploaded};
use grammers_client::message::{InputMessage, Message, ReplyMarkup};
use grammers_client::update::{CallbackQuery, Update};
use grammers_session::storages::SqliteSession;
use grammers_session::types::{PeerKind, PeerRef};
use grammers_tl_types as tl;
use jbot_core::curl::{get_client, stream_download, stream_download_with_callback};
use jbot_core::database as db;
use jbot_core::progress::{Progress, ProgressStyle};
use jbot_core::utils::upload_file_with_progress;
use regex::regex;
use tracing::{error, info, warn};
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
    client: Client,
    peer_ref: PeerRef,
    reply_to: Option<i32>,
    aid: String,
    prefix: String,
    bar: Progress,
    msg: String,
    down_client: wreq::Client,
    headers: Vec<(&'static str, String)>,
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
        let down_client = get_client().redirect(Policy::limited(5)).build()?;
        let headers = vec![("referer", "https://www.douyin.com/".to_string())];

        Ok(Self {
            client,
            peer_ref,
            reply_to,
            aid: aid.to_string(),
            prefix,
            bar,
            msg: String::new(),
            down_client,
            headers,
        })
    }

    async fn get_detail(&mut self) -> Option<types::AwemeDetail> {
        let wreq_client = get_client().build().ok()?;
        let detail = match get_aweme_detail(&wreq_client, &self.aid).await {
            Ok(d) => d,
            Err(e) => {
                error!("{} 获取 Aweme 失败: {e}", self.prefix);
                return None;
            }
        };
        self.msg = parse_msg(&detail);

        Some(detail)
    }

    pub async fn run(mut self) {
        let detail = match self.get_detail().await {
            Some(detail) => detail,
            None => {
                self.bar.edit(format!("{} 信息获取失败", self.prefix));
                return;
            }
        };

        if let Some(images) = detail.images {
            self.send_images(&images).await;

            self.bar.rebuild(self.client.clone());

            if let Some(ref music) = detail.music {
                self.send_music(music, &detail.video).await
            }
        } else if let Some(ref video) = detail.video {
            self.send_play_video(video).await;
        }

        if let Ok(mid) = self.bar.finish().await {
            let _ = mid.delete().await;
        }
    }

    pub async fn run_send_watermark_video(mut self) {
        let detail = match self.get_detail().await {
            Some(detail) => detail,
            None => {
                self.bar.edit(format!("{} 信息获取失败", self.prefix));
                return;
            }
        };
        let Some(ref video) = detail.video else {
            return;
        };

        if let Some(ref download_addr) = video.download_addr
            && let Some(url) = download_addr.url_list.last()
        {
            let thumb = self
                .upload_cover(&video.origin_cover, &format!("douyin_{}", self.aid))
                .await;
            let key = format!("douyin_{}_down", self.aid);
            let duration = Duration::from_millis(video.duration as u64);

            if let Err(e) = self
                .send_video(
                    url,
                    key,
                    download_addr.width,
                    download_addr.height,
                    duration,
                    thumb,
                )
                .await
            {
                error!("发送视频失败: {e}");
            }
        }

        if let Ok(mid) = self.bar.finish().await {
            let _ = mid.delete().await;
        }
    }

    async fn send_play_video(&self, video: &types::Video) {
        let thumb = self
            .upload_cover(&video.origin_cover, &format!("douyin_{}", self.aid))
            .await;
        let duration = Duration::from_millis(video.duration as u64);

        let key = format!("douyin_{}_play", self.aid);
        let url = video.play_addr.url_list.last().unwrap();
        if let Err(e) = self
            .send_video(
                url,
                key,
                video.play_addr.width,
                video.play_addr.height,
                duration,
                thumb,
            )
            .await
        {
            error!("发送视频失败: {e}");
        } else {
            if let Err(e) = self
                .client
                .send_message(
                    self.peer_ref,
                    InputMessage::new()
                        .text("获取完成")
                        .reply_markup(ReplyMarkup::from_buttons_row(&[
                            GetWatermarkVideoButton::new(&self.aid),
                        ]))
                        .reply_to(self.reply_to),
                )
                .await
            {
                error!("发送消息失败: {e}");
            }
        }
    }

    async fn send_video(
        &self,
        url: &str,
        key: String,
        w: i32,
        h: i32,
        duration: Duration,
        thumb: Option<Uploaded>,
    ) -> anyhow::Result<()> {
        let media = if let Some(m) = db::get_media(&key).await? {
            info!("使用缓存: {key}");
            m
        } else {
            let name = format!("{key}.mp4");

            let p = format!("{} 下载视频中...", self.prefix);
            info!("{p}");
            self.bar.set_style(ProgressStyle::Size);
            self.bar.set_prefix(&p);
            let path = match stream_download_with_callback(
                &self.down_client,
                url,
                &name,
                &self.headers,
                |downloaded, total| {
                    self.bar.update(downloaded, total);
                },
            )
            .await
            {
                Ok(path) => path,
                Err(e) => {
                    let tip = format!("{} 视频下载失败: {e}", self.prefix);
                    error!("{tip}");
                    self.bar.edit(tip);
                    return Ok(());
                }
            };

            let p = format!("{} 上传中...", self.prefix);
            info!("{p}");
            self.bar.set_style(ProgressStyle::Size);
            self.bar.set_prefix(&p);
            let Ok(uploaded) = upload_file_with_progress(&self.client, path, |uploaded, total| {
                self.bar.update(uploaded, Some(total));
            })
            .await
            else {
                self.bar.edit(&format!("{} 上传失败", self.prefix));
                return Ok(());
            };

            InputVideo::new(uploaded)
                .nosound_video(true)
                .spoiler(false)
                .thumb(thumb)
                .mime_type("video/mp4")
                .duration(duration)
                .size(w, h)
                .into()
        };

        match self
            .client
            .send_message(
                self.peer_ref,
                InputMessage::new()
                    .html(&self.msg)
                    .media(media)
                    .reply_to(self.reply_to),
            )
            .await
        {
            Ok(message) => match db::insert_from_message(&message, Some(&key)).await {
                Ok(_) => {
                    info!("添加缓存视频: {key}");
                }
                Err(e) => {
                    error!("添加缓存视频 {key} 失败: {e}");
                }
            },
            Err(e) => {
                error!("消息发送失败: {e}");
            }
        }

        Ok(())
    }

    async fn send_images(&self, images: &[types::Image]) {
        let count = images.len();
        let mut medias = Vec::with_capacity(count);
        let map_key = |index: usize, image: &types::Image| match image.video {
            None => format!("douyin_image_{}_p{}", self.aid, index),
            Some(_) => format!("douyin_image_video_{}_p{}", self.aid, index),
        };

        self.bar.set_total(count);
        self.bar.set_style(ProgressStyle::Plain);

        for (index, image) in images.iter().enumerate() {
            let key = map_key(index, image);
            let human_index = index + 1;

            let mut media = if let Some(m) = db::get_media(&key).await.ok().flatten() {
                info!("使用已发送过的媒体: {key}");
                InputMedia::new().media(m)
            } else if let Some(ref video) = image.video {
                let thumb = self.upload_cover(&video.cover, &key).await;

                let w = video.play_addr.width;
                let h = video.play_addr.height;
                let duration = Duration::from_millis(video.duration as u64);
                let url = video.play_addr.url_list.last().unwrap();
                let name = format!("{key}.mp4");

                self.bar.set_prefix(&format!("{} 下载动图中", self.prefix));
                self.bar.update(human_index, None);

                let path = match stream_download(&self.down_client, url, &name, &self.headers).await
                {
                    Ok(path) => path,
                    Err(e) => {
                        let tip = format!("{} 动图 {human_index} 下载失败: {e}", self.prefix);
                        error!("{tip}");
                        self.bar.edit(&tip);
                        return;
                    }
                };

                let uploaded = match self.client.upload_file(path).await {
                    Ok(u) => u,
                    Err(_) => {
                        let p = format!("{} 上传动图 {human_index} 失败", self.prefix);
                        error!("{p}");
                        self.bar.edit(p);
                        return;
                    }
                };

                InputMedia::new().media(
                    InputVideo::new(uploaded)
                        .thumb(thumb)
                        .mime_type("video/mp4")
                        .duration(duration)
                        .size(w, h),
                )
            } else {
                let name = format!("{key}.jpeg");
                let url = image.url_list.last().unwrap();
                self.bar.set_prefix(&format!("{} 下载图片中", self.prefix));
                self.bar.update(human_index, None);

                let path =
                    match stream_download(&self.down_client, &url, &name, &self.headers).await {
                        Ok(path) => path,
                        Err(e) => {
                            let tip = format!("{} 图片 {human_index} 下载失败: {e}", self.prefix);
                            error!("{tip}");
                            self.bar.edit(tip);
                            return;
                        }
                    };

                let Ok(uploaded) = self.client.upload_file(path).await else {
                    let tip = format!("{} 图片 {human_index} 上传失败", self.prefix);
                    error!("{tip}");
                    self.bar.edit(tip);
                    return;
                };

                InputMedia::new().mime_type("image/jpeg").photo(uploaded)
            };

            if index == 0 {
                media = media.html(&self.msg).reply_to(self.reply_to);
            }
            medias.push(media)
        }

        let messages = match self.client.send_album(self.peer_ref, medias).await {
            Ok(messages) => messages,
            Err(e) => {
                let tip = format!("{} 媒体发送失败", self.prefix);
                error!("{tip}: {e}");
                self.bar.edit(tip);
                return;
            }
        };

        for (index, message) in messages.into_iter().enumerate() {
            let key = map_key(index, images.get(index).unwrap());
            if let Some(m) = message {
                match db::insert_from_message(&m, Some(&key)).await {
                    Ok(_) => {
                        info!("添加缓存媒体: {key}");
                    }
                    Err(e) => {
                        error!("添加缓存媒体 {key} 失败: {e}");
                    }
                }
            }
        }
    }

    async fn upload_cover(&self, cover: &types::Addr, key: &str) -> Option<Uploaded> {
        let Some(cover_url) = cover.url_list.last() else {
            return None;
        };

        let file_name = format!("{key}_cover.jpg");
        match stream_download(&self.down_client, cover_url, &file_name, &self.headers).await {
            Ok(path) => match self.client.upload_file(path).await {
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
                    let tip = format!("{} {}", self.prefix, music.offline_desc);
                    error!("{tip}");
                    self.bar.edit(tip);
                    return;
                }
            },
        };
        let name = format!("{key}.mp3");

        self.bar
            .set_prefix(&format!("{} 下载音乐中...", self.prefix));
        let path = match stream_download(&self.down_client, url, &name, &self.headers).await {
            Ok(path) => path,
            Err(e) => {
                let tip = format!("{} 音乐下载失败: {e}", self.prefix);
                error!("{tip}");
                self.bar.edit(tip);
                return;
            }
        };

        let p = format!("{} 上传音乐中...", self.prefix);
        info!("{p}");
        let uploaded = match self.client.upload_file(path).await {
            Ok(u) => u,
            Err(_) => {
                let tip = format!("{} 上传音乐失败", self.prefix);
                error!("{tip}");
                self.bar.edit(&tip);
                return;
            }
        };

        let media = InputAudio::new(uploaded)
            .thumb(thumb)
            .mime_type("audio/mp3")
            .duration(Duration::from_millis(music.duration as u64))
            .title(Some(music.title.clone()))
            .performer(Some(music.author.clone()));

        let message = match self
            .client
            .send_message(
                self.peer_ref,
                InputMessage::new()
                    .html(&self.msg)
                    .media(media)
                    .reply_to(self.reply_to),
            )
            .await
        {
            Ok(message) => message,
            Err(e) => {
                error!("消息发送失败: {e}");
                return;
            }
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
