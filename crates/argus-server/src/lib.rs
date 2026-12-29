pub mod adpcm;
pub mod agent;
pub mod alerts;
pub mod alerts_api;
pub mod assistants;
pub mod baichuan;
pub mod brief;
pub mod calendar;
pub mod camstill;
pub mod config;
pub mod detect;
pub mod devices;
pub mod dooraudio;
pub mod doorbell;
pub mod doortest;
pub mod faces;
pub mod garage;
pub mod greeter;
pub mod home;
pub mod http;
pub mod lists;
pub mod live;
pub mod livecall;
pub mod mcp;
pub mod mqtt;
pub mod plan;
pub mod plan_agent;
pub mod plan_image;
pub mod plan_import;
pub mod push;
pub mod recent;
pub mod recorder;
pub mod reminders;
pub mod reolink;
pub mod replay;
pub mod s3;
pub mod search;
pub mod sensors;
pub mod spend;
pub mod stills;
pub mod storage;
pub mod summaries;
pub mod timearg;
pub mod triggers;
pub mod voice;
pub mod voicerelay;
pub mod voices;
pub mod wake;
pub mod weather;
pub mod zigbee;
pub mod zones;

/// Now, Unix ms.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
