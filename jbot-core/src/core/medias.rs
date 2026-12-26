use std::borrow::Cow;
use std::fmt::Write;
use std::path::Path;
use std::time::Duration;

use grammers_client::Client;
use grammers_client::media::{InputMedia, InputVideo, Uploaded};
use grammers_client::message::{InputMessage, Message, ReplyMarkup};
use grammers_session::types::PeerRef;
use tracing::{error, trace, warn};

use crate::curl::stream_download;
use crate::database as db;
use crate::ffmpeg;
use crate::progress::Progress;

const BATCH_SIZE: usize = 10;

enum MediaKind {
    Photo,
    Video { thumb_url: Option<String> },
}

pub struct Media {
    key: String,
    url: String,
    ext: &'static str,
    kind: MediaKind,
}

impl Media {
    pub fn new(key: &str, url: &str, thumb_url: Option<&str>, mime_type: &str) -> Option<Self> {
        Some(match mime_type {
            "image/jpeg" => Self::jpg(key, url),
            "image/png" => Self {
                key: key.to_string(),
                url: url.to_string(),
                ext: "png",
                kind: MediaKind::Photo,
            },
            "image/webp" => Self {
                key: key.to_string(),
                url: url.to_string(),
                ext: "webp",
                kind: MediaKind::Photo,
            },
            "image/gif" => Self {
                key: key.to_string(),
                url: url.to_string(),
                ext: "gif",
                kind: MediaKind::Video {
                    thumb_url: thumb_url.map(|url| url.to_string()),
                },
            },
            "video/mp4" => Self::mp4(key, url, thumb_url),
            "video/webm" => Self {
                key: key.to_string(),
                url: url.to_string(),
                ext: "webm",
                kind: MediaKind::Video {
                    thumb_url: thumb_url.map(|url| url.to_string()),
                },
            },
            _ => return None,
        })
    }

    pub fn jpg(key: &str, url: &str) -> Self {
        Self {
            key: key.to_string(),
            url: url.to_string(),
            ext: "jpg",
            kind: MediaKind::Photo,
        }
    }

    pub fn mp4(key: &str, url: &str, thumb_url: Option<&str>) -> Self {
        Self {
            key: key.to_string(),
            url: url.to_string(),
            ext: "mp4",
            kind: MediaKind::Video {
                thumb_url: thumb_url.map(|url| url.to_string()),
            },
        }
    }
}

pub struct Sender {
    pub client: Client,
    pub peer_ref: PeerRef,
    pub reply_to: Option<i32>,
    pub msg: String,
    pub bar: Progress,
    pub wreq_client: wreq::Client,
    pub log_prefix: String,
}

impl Sender {
    pub async fn reply(&self, message: impl Into<InputMessage>) -> Option<Message> {
        match self
            .client
            .send_message(self.peer_ref, message.into().reply_to(self.reply_to))
            .await
        {
            Ok(message) => Some(message),
            Err(e) => {
                error!("{} 回复消息失败: {e}", self.log_prefix);
                None
            }
        }
    }

    pub async fn send(
        &self,
        files: Vec<Media>,
        complete_buttons: impl Fn(&[i32]) -> Option<ReplyMarkup>,
    ) {
        let mut medias = Vec::with_capacity(4);
        let mut sent_count = 0;
        let count = files.len();
        self.bar.set_total(count);

        for (index, media) in files.iter().enumerate() {
            let cache = db::get_media(&media.key).await.unwrap();

            let mut input_media = if let Some(input_media) = cache {
                trace!("使用已发送过的媒体: {}", media.key);
                InputMedia::new().media(input_media)
            } else if let Some(input_media) = self.resolve_media(index, &media).await {
                input_media
            } else {
                error!("暂不支持的媒体");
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
                        let tip = format!("{} 媒体发送失败", self.log_prefix);
                        error!("{tip}: {e:?}");
                        let _ = self.reply(&tip).await;
                        return;
                    }
                };

                for (i, message) in messages.iter().enumerate() {
                    let key = &files[sent_count + i].key;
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
                let mut msg = InputMessage::new().text(&format!("{} 解析完成", self.log_prefix));
                if let Some(reply_markup) = complete_buttons(&message_ids) {
                    msg = msg.reply_markup(reply_markup)
                }
                let _ = self.reply(msg).await;

                sent_count += chunk_size;

                self.bar.rebuild(self.client.clone());
            }
        }
    }

    async fn resolve_media(&self, index: usize, media: &Media) -> Option<InputMedia> {
        self.bar
            .set_prefix(&format!("{} 媒体下载中", self.log_prefix));
        self.bar.update(index + 1, None);

        let url = &media.url;
        let ext = &media.ext;
        let key = &media.key;
        let name = format!("{}.{}", key, ext);
        let path = match stream_download(&self.wreq_client, &url, &name, &[]).await {
            Ok(path) => path,
            Err(e) => {
                let tip = format!("{} 媒体 {} 下载失败", self.log_prefix, index + 1);
                error!("{tip}: {e}");
                let _ = self.reply(&tip).await;
                return None;
            }
        };

        let path = match media.kind {
            MediaKind::Photo => {
                if *ext == "jpg" {
                    path
                } else {
                    let output = path.with_file_name(format!("{}_jpg.jpg", key));
                    match to_jpg(&path, &output).await {
                        Ok(()) => output,
                        Err(e) => {
                            let tip = format!("{} 媒体 {} 转码失败", self.log_prefix, index + 1);
                            error!("{tip}: {e}");
                            let _ = self.reply(&tip).await;
                            return None;
                        }
                    }
                }
            }
            MediaKind::Video { .. } => {
                if *ext == "mp4" {
                    path
                } else {
                    let output = path.with_file_name(&format!("{}_mp4.mp4", key));
                    match to_mp4(&path, &output).await {
                        Ok(()) => output,
                        Err(e) => {
                            let tip = format!("{} 媒体 {} 转码失败", self.log_prefix, index + 1);
                            error!("{tip}: {e}");
                            let _ = self.reply(&tip).await;
                            return None;
                        }
                    }
                }
            }
        };

        let uploaded = match self.client.upload_file(&path).await {
            Ok(uploaded) => uploaded,
            Err(e) => {
                let tip = format!("{} 媒体 {} 上传失败", self.log_prefix, index + 1);
                error!("{tip}: {e}");
                let _ = self.reply(&tip).await;
                return None;
            }
        };

        Some(self.build_media(media, &path, uploaded, false).await)
    }

    pub async fn build_media(
        &self,
        media: &Media,
        path: &Path,
        uploaded: Uploaded,
        original: bool,
    ) -> InputMedia {
        if original {
            InputMedia::new().document(uploaded)
        } else {
            let key = &media.key;
            match &media.kind {
                MediaKind::Photo => InputMedia::new().mime_type("image/jpeg").photo(uploaded),
                MediaKind::Video { thumb_url } => {
                    let thumb = self.upload_thumb(thumb_url, key).await;

                    let duration = match ffmpeg::get_duration(&path).await {
                        Ok(Some(duration)) => duration,
                        Ok(None) => {
                            warn!("获取视频 ({}) 时长失败", path.display());
                            Duration::ZERO
                        }
                        Err(e) => {
                            warn!("获取视频 ({}) 时长失败: {e}", path.display());
                            Duration::ZERO
                        }
                    };

                    let (width, height) = ffmpeg::get_dimension(&path)
                        .await
                        .unwrap_or_default()
                        .unwrap_or((100, 100));

                    InputMedia::new().media(
                        InputVideo::new(uploaded)
                            .thumb(thumb)
                            .mime_type("video/mp4")
                            .supports_streaming(true)
                            .duration(duration)
                            .size(width as i32, height as i32),
                    )
                }
            }
        }
    }

    async fn upload_thumb(&self, thumb_url: &Option<String>, key: &str) -> Option<Uploaded> {
        let Some(url) = thumb_url else {
            return None;
        };

        let ext = match Path::new(
            url.split_once('?')
                .map_or(url.as_str(), |(prefix, _)| prefix),
        )
        .extension()
        {
            Some(ext) => ext.to_string_lossy(),
            None => Cow::Borrowed("jpg"),
        };
        let name = format!("{}_thumb.{}", key, ext);
        let path = match stream_download(&self.wreq_client, url, &name, &[]).await {
            Ok(path) => path,
            Err(e) => {
                warn!("下载 {name} 失败: {e}");
                return None;
            }
        };

        let output = path.with_file_name(format!("{}_thumb_jpg.jpg", key));
        let path = if ext == "jpg" {
            path
        } else {
            match to_jpg(&path, &output).await {
                Ok(()) => output,
                Err(e) => {
                    warn!("{} thumb 转码失败: {e}", self.log_prefix);
                    return None;
                }
            }
        };

        match self.client.upload_file(path).await {
            Ok(uploaded) => Some(uploaded),
            Err(e) => {
                warn!("上传 {name} 失败: {e}");
                None
            }
        }
    }
}

async fn to_jpg(input: &Path, output: &Path) -> Result<(), ffmpeg::FFmpegError> {
    ffmpeg::FFmpeg::new()
        .arg("-i")
        .arg(input)
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=white",
            "-frames:v",
            "1",
            "-filter_complex",
            "[1][0]scale2ref[bg][img];[bg][img]overlay",
            "-y",
        ])
        .arg(output)
        .run()
        .await
}

async fn to_mp4(input: &Path, output: &Path) -> Result<(), ffmpeg::FFmpegError> {
    ffmpeg::FFmpeg::new()
        .arg("-i")
        .arg(input)
        .args([
            "-y",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ])
        .arg(output)
        .run()
        .await
}
