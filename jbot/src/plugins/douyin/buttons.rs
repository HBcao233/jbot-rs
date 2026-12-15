use grammers_client::message::Button;
use jbot_core::id;

pub struct GetWatermarkVideoButton;

impl GetWatermarkVideoButton {
    const ID: [u8; 4] = id!("get_douyin_watermark_video");

    pub fn new(aweme_id: &str) -> Button {
        let mut data = Vec::new();
        data.extend_from_slice(&Self::ID);
        data.extend_from_slice(&aweme_id.as_bytes());

        Button::data("获取带水印视频", data)
    }

    pub fn from_data(data: &[u8]) -> Option<String> {
        if &data[..4] == Self::ID {
            std::str::from_utf8(&data[4..]).ok().map(|s| s.to_owned())
        } else {
            None
        }
    }
}
