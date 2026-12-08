//! การเชื่อมต่อ capture ของ PipeWire สำหรับ stream ที่ผู้ใช้เลือกไว้เท่านั้น
//!
//! PipeWire แปลงรูปแบบต้นทางให้เป็น mono `f32` 16 kHz ตาม format ที่ร้องขอ
//! จากนั้น callback จะประทับเวลาโดยประมาณและส่งเสียงเข้าคิวแบบไม่รอ เพื่อไม่ให้
//! งาน STT ที่ช้ากว่าทำให้ real-time callback สะดุด

use std::{mem::size_of, time::Instant};

use libspa_sys as spa_sys;
use pipewire as pw;
use pw::spa;

use crate::{
    audio::{AudioBufferPool, LatestQueue, SAMPLE_RATE_HZ, SourceAudioChunk},
    audio_source::{AudioSourceEvent, StreamInfo},
};

/// สถานะที่ผูกกับ PipeWire callback ของ stream เดียว
struct CaptureUserData {
    /// คิวร่วมที่ส่งก้อนเสียงไปยัง mixer
    audio: LatestQueue<SourceAudioChunk>,
    /// runtime node ID ของ source นี้
    source_id: u32,
    /// รุ่น pipeline ที่ runtime กำหนดให้ capture session นี้
    generation: u64,
    /// บัฟเฟอร์ที่จอง heap ล่วงหน้าเพื่อไม่ให้ callback ต้อง allocate
    buffers: AudioBufferPool,
}

/// จำนวนก้อนสูงสุดที่ callback ของ stream เดียวถือค้างรอ mixer ได้
const CAPTURE_BUFFER_COUNT: usize = 8;
/// ความจุต่อก้อนหนึ่งวินาที รองรับ PipeWire quantum ปกติโดยไม่ขยาย heap
const CAPTURE_BUFFER_MAX_SAMPLES: usize = SAMPLE_RATE_HZ as usize;

/// เจ้าของ PipeWire stream ที่กำลัง capture และตัดการเชื่อมต่อได้อย่างปลอดภัย
pub(super) struct CaptureSession {
    /// ยกเลิกการลงทะเบียน listener ก่อนทำลาย stream
    _listener: pw::stream::StreamListener<CaptureUserData>,
    stream: pw::stream::StreamRc,
    generation: u64,
}

impl CaptureSession {
    /// ขอให้ PipeWire หยุดส่งบัฟเฟอร์ของ source นี้
    pub(super) fn disconnect(&self) {
        let _ = self.stream.disconnect();
    }

    /// คืนรุ่น pipeline ของ session เพื่อผูก event หยุดกับรอบที่ถูกต้อง
    pub(super) const fn generation(&self) -> u64 {
        self.generation
    }
}

/// สร้าง capture stream ที่เจาะจง node และร้องขอเสียง mono `f32` 16 kHz
pub(super) fn create_capture(
    core: &pw::core::CoreRc,
    info: &StreamInfo,
    generation: u64,
    audio: LatestQueue<SourceAudioChunk>,
    events: std::sync::mpsc::Sender<AudioSourceEvent>,
) -> Result<CaptureSession, String> {
    let target = info
        .object_serial
        .as_deref()
        .filter(|value| !value.is_empty())
        .or_else(|| info.node_name.as_deref().filter(|value| !value.is_empty()))
        .ok_or_else(|| {
            format!(
                "stream {} has no targetable PipeWire identity",
                info.runtime_id
            )
        })?;

    let stream = pw::stream::StreamRc::new(
        core.clone(),
        "subtitle-live-selected-capture",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Speech",
            "target.object" => target,
            "node.dont-reconnect" => "true",
        },
    )
    .map_err(|error| {
        format!(
            "failed to create capture for stream {}: {error}",
            info.runtime_id
        )
    })?;

    let listener = stream
        .add_local_listener_with_user_data(CaptureUserData {
            audio,
            source_id: info.runtime_id,
            generation,
            buffers: AudioBufferPool::new(CAPTURE_BUFFER_COUNT, CAPTURE_BUFFER_MAX_SAMPLES),
        })
        .state_changed({
            let state_events = events.clone();
            let source_id = info.runtime_id;
            let audio_generation = generation;
            move |_, _, _, state| match state {
                pw::stream::StreamState::Streaming => {
                    let _ = state_events.send(AudioSourceEvent::CaptureStarted {
                        runtime_id: source_id,
                        audio_generation,
                    });
                }
                pw::stream::StreamState::Error(message) => {
                    let _ = state_events.send(AudioSourceEvent::CaptureError {
                        runtime_id: source_id,
                        audio_generation,
                        message: format!(
                            "PipeWire capture failed for stream {source_id}: {message}"
                        ),
                    });
                }
                _ => {}
            }
        })
        .process(|stream, user_data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };

            let offset = data.chunk().offset() as usize;
            let size = data.chunk().size() as usize;
            let Some(bytes) = data.data() else {
                return;
            };
            let end = offset.saturating_add(size).min(bytes.len());
            if offset >= end {
                return;
            }

            let sample_bytes = &bytes[offset..end];
            let sample_count = sample_bytes.len() / size_of::<f32>();
            // pool ว่างหรือ quantum ใหญ่กว่าที่เตรียมไว้ให้ทิ้งรอบนี้แทนการ allocate/block
            let Some(mut samples) = user_data.buffers.try_acquire(sample_count) else {
                return;
            };
            // อ่านเฉพาะช่วงที่ PipeWire ระบุใน chunk และไม่แตะ padding ของบัฟเฟอร์
            for sample in sample_bytes.chunks_exact(size_of::<f32>()) {
                samples.push(f32::from_le_bytes([
                    sample[0], sample[1], sample[2], sample[3],
                ]));
            }
            let captured_end = Instant::now();
            let sample_duration =
                std::time::Duration::from_secs_f64(samples.len() as f64 / SAMPLE_RATE_HZ as f64);
            // ห้ามทำ formatting หรือ I/O ของ log ใน callback นี้ เพราะจะรบกวน PipeWire
            user_data.audio.push_latest(SourceAudioChunk {
                generation: user_data.generation,
                source_id: user_data.source_id,
                samples,
                captured_at: captured_end
                    .checked_sub(sample_duration)
                    .unwrap_or(captured_end),
            });
        })
        .register()
        .map_err(|error| {
            format!(
                "failed to register capture listener for stream {}: {error}",
                info.runtime_id
            )
        })?;

    // การกำหนด format ตรงนี้ให้ PipeWire/session manager ทำ conversion ก่อน callback
    let format = spa::pod::Value::Object(spa::pod::Object {
        type_: spa_sys::SPA_TYPE_OBJECT_Format,
        id: spa_sys::SPA_PARAM_EnumFormat,
        properties: vec![
            spa::pod::Property {
                key: spa_sys::SPA_FORMAT_mediaType,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Id(spa::utils::Id(spa_sys::SPA_MEDIA_TYPE_audio)),
            },
            spa::pod::Property {
                key: spa_sys::SPA_FORMAT_mediaSubtype,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Id(spa::utils::Id(spa_sys::SPA_MEDIA_SUBTYPE_raw)),
            },
            spa::pod::Property {
                key: spa_sys::SPA_FORMAT_AUDIO_format,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Id(spa::utils::Id(spa_sys::SPA_AUDIO_FORMAT_F32_LE)),
            },
            spa::pod::Property {
                key: spa_sys::SPA_FORMAT_AUDIO_rate,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Int(SAMPLE_RATE_HZ as i32),
            },
            spa::pod::Property {
                key: spa_sys::SPA_FORMAT_AUDIO_channels,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Int(1),
            },
        ],
    });
    let values =
        spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &format)
            .map_err(|error| format!("failed to serialize capture format: {error}"))?
            .0
            .into_inner();
    let pod = spa::pod::Pod::from_bytes(&values)
        .ok_or_else(|| format!("invalid capture format for stream {}", info.runtime_id))?;
    let mut params = [pod];

    stream
        .connect(
            spa::utils::Direction::Input,
            Some(info.runtime_id),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|error| {
            format!(
                "failed to connect capture for stream {}: {error}",
                info.runtime_id
            )
        })?;

    Ok(CaptureSession {
        _listener: listener,
        stream,
        generation,
    })
}
