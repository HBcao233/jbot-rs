use grammers_client::message::Button;
use jbot_core::id;

pub struct GetOriginalButton;

impl GetOriginalButton {
    const ID: [u8; 4] = id!("twitter_get_original");

    pub fn new(tid: u64) -> Button {
        let mut data = Vec::new();
        data.extend_from_slice(&Self::ID);
        data.extend_from_slice(&tid.to_le_bytes());
        Button::data("获取原图", data)
    }

    pub fn from_data(data: &[u8]) -> Option<u64> {
        if &data[..4] == Self::ID {
            let tid = u64::from_le_bytes(data[4..12].try_into().unwrap());
            Some(tid)
        } else {
            None
        }
    }
}

pub struct SwitchBriefButton;

impl SwitchBriefButton {
    pub const ID: [u8; 4] = id!("twitter_switch_brief");

    pub fn new(tid: u64, will_brief: bool, msg_id: i32) -> Button {
        let mut data = Vec::new();
        data.extend_from_slice(&Self::ID);
        data.extend_from_slice(&tid.to_le_bytes());

        let flag: i32 = if will_brief { 1 } else { 0 };
        data.extend_from_slice(&flag.to_le_bytes());
        data.extend_from_slice(&msg_id.to_le_bytes());

        let text = if will_brief {
            "简略描述"
        } else {
            "详细描述"
        };
        Button::data(text, data)
    }

    pub fn from_data(data: &[u8]) -> Option<(u64, bool, i32)> {
        if &data[..4] == Self::ID {
            let tid = u64::from_le_bytes(data[4..12].try_into().unwrap());
            let flag = i32::from_le_bytes(data[12..16].try_into().unwrap());
            let brief = flag & 1 != 0;
            let msg_id = i32::from_le_bytes(data[16..20].try_into().unwrap());
            Some((tid, brief, msg_id))
        } else {
            None
        }
    }
}
