use std::{collections::BTreeMap, marker::PhantomData};

use cam_recorder_config::{TunedCamera, TunedValues};
use cam_recorder_model::{CameraName, SegmentWindow};
use cam_recorder_tuning::{
    Accepted, CameraState, Command, Field, FieldError, FileState, Lease, Operation, OperationState,
    Refusal, Request, RunId, Status, Suggestion, SuggestionKind, Version,
};
use serde::{Deserialize, Serialize, de};
use serde_json::{Value, json};

pub(crate) struct Order {
    pub client: String,
    pub id: String,
    pub command: Command,
}

// Derived structs also accept positional arrays. Settings need field names
// because adjacent numbers such as gain and black level can both be valid.
// Pass the map straight through so serde still sees duplicate fields.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: de::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        struct Fields<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Fields<T> {
            type Value = Object<T>;

            fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
                out.write_str("a JSON object")
            }

            fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(map)).map(Object)
            }
        }

        input.deserialize_map(Fields(PhantomData))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    client: String,
    id: String,
    version: Object<Counter>,
    lease: Option<Object<Counter>>,
    request: BrowserRequest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Counter {
    run: String,
    number: String,
}

impl Counter {
    fn parse(&self) -> Option<(RunId, u64)> {
        parse_counter(&self.run, &self.number)
    }
}

pub(crate) fn parse_counter(run: &str, number: &str) -> Option<(RunId, u64)> {
    if run.len() != 32
        || !run.bytes().all(|b| b.is_ascii_hexdigit())
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let bytes = u128::from_str_radix(run, 16).ok()?.to_be_bytes();
    Some((RunId::from_bytes(bytes), number.parse().ok()?))
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control)
}

fn counter(run: RunId, number: u64) -> Value {
    json!({"run": run.to_string(), "number": number.to_string()})
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum BrowserRequest {
    Claim,
    TakeOver,
    Release,
    Unlock,
    Stage(Object<Draft>),
    Copy(String),
    Reset(String),
    Discard,
    UseSuggestion(String),
    Apply,
    EditRegion(String),
    EndRegionEdit,
    Lock,
    Save,
    Reload,
}

pub(crate) fn parse(bytes: &[u8]) -> Option<Order> {
    let Object(Body {
        client,
        id,
        version: Object(version),
        lease,
        request,
    }) = serde_json::from_slice(bytes).ok()?;
    if !valid_name(&client) || !valid_name(&id) {
        return None;
    }
    let (run, number) = version.parse()?;
    let version = Version { run, number };
    let command = match (request, lease) {
        (BrowserRequest::Claim, None) => Command::Claim { version },
        (BrowserRequest::TakeOver, None) => Command::TakeOver { version },
        (edit, Some(Object(lease))) => {
            let (run, number) = lease.parse()?;
            let lease = Lease { run, number };
            let request = controlled(edit)?;
            Command::InControl {
                version,
                lease,
                request,
            }
        }
        _ => return None,
    };
    Some(Order {
        client,
        id,
        command,
    })
}

fn controlled(edit: BrowserRequest) -> Option<Request> {
    Some(match edit {
        BrowserRequest::Claim | BrowserRequest::TakeOver => return None,
        BrowserRequest::Release => Request::Release,
        BrowserRequest::Unlock => Request::Unlock,
        BrowserRequest::Stage(Object(draft)) => Request::Stage(TunedValues {
            pixel_format: draft.pixel_format.parse().ok()?,
            frame_rate_hz: draft.frame_rate_hz,
            pre_trigger_frames: draft.pre_trigger_frames,
            post_trigger_frames: draft.post_trigger_frames,
            cameras: draft
                .cameras
                .into_iter()
                .map(|(name, camera)| Some((name.parse().ok()?, camera.0)))
                .collect::<Option<_>>()?,
        }),
        BrowserRequest::Copy(key) => {
            let Field::Camera(name, field) = key.parse().ok()? else {
                return None;
            };
            Request::Copy(name, field)
        }
        BrowserRequest::Reset(key) => Request::Reset(key.parse().ok()?),
        BrowserRequest::Discard => Request::Discard,
        BrowserRequest::UseSuggestion(kind) => Request::UseSuggestion(match kind.as_str() {
            "lower-rate" => SuggestionKind::LowerRate,
            "shorter-exposure" => SuggestionKind::ShorterExposure,
            "smaller-region" => SuggestionKind::SmallerRegion,
            _ => return None,
        }),
        BrowserRequest::Apply => Request::Apply,
        BrowserRequest::EditRegion(name) => Request::EditRegion(name.parse().ok()?),
        BrowserRequest::EndRegionEdit => Request::EndRegionEdit,
        BrowserRequest::Lock => Request::Lock,
        BrowserRequest::Save => Request::Save,
        BrowserRequest::Reload => Request::Reload,
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    pixel_format: String,
    frame_rate_hz: f64,
    pre_trigger_frames: f64,
    post_trigger_frames: f64,
    #[serde(deserialize_with = "cameras")]
    cameras: BTreeMap<String, Camera>,
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct Camera(#[serde(with = "Settings")] TunedCamera);

#[derive(Serialize, Deserialize)]
#[serde(remote = "TunedCamera", deny_unknown_fields)]
struct Settings {
    #[serde(rename = "roi")]
    readout_region: [f64; 4],
    exposure_time_us: f64,
    gain_db: f64,
    black_level: f64,
    gamma: f64,
    reverse_horizontal: bool,
    reverse_vertical: bool,
    orientation_degrees: f64,
}

// A plain map silently keeps the last set of settings for a repeated camera.
fn cameras<'de, D: de::Deserializer<'de>>(input: D) -> Result<BTreeMap<String, Camera>, D::Error> {
    struct Cameras;
    impl<'de> de::Visitor<'de> for Cameras {
        type Value = BTreeMap<String, Camera>;
        fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
            out.write_str("one setting group per camera")
        }
        fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut cameras = BTreeMap::new();
            while let Some((name, Object(camera))) = map.next_entry()? {
                if cameras.insert(name, camera).is_some() {
                    return Err(de::Error::custom("repeated camera"));
                }
            }
            Ok(cameras)
        }
    }
    input.deserialize_map(Cameras)
}

fn draft(values: &TunedValues) -> Draft {
    Draft {
        pixel_format: values.pixel_format.to_string(),
        frame_rate_hz: values.frame_rate_hz,
        pre_trigger_frames: values.pre_trigger_frames,
        post_trigger_frames: values.post_trigger_frames,
        cameras: values
            .cameras
            .iter()
            .map(|(name, camera)| (name.to_string(), Camera(camera.clone())))
            .collect(),
    }
}

fn errors(errors: &[FieldError]) -> Vec<Value> {
    errors
        .iter()
        .map(|e| json!({"field": e.field, "message": e.to_string()}))
        .collect()
}

pub(crate) fn receipt(reply: Result<Accepted, Refusal>) -> Value {
    match reply {
        Ok(a) => json!({"accepted": true, "version": counter(a.version.run, a.version.number),
            "lease": a.lease.map(|l| counter(l.run, l.number))}),
        Err(r) => json!({"accepted": false, "version": counter(r.version.run, r.version.number),
            "reason": format!("{:?}", r.reason), "message": r.reason.to_string(), "fields": errors(&r.fields)}),
    }
}

pub(crate) fn operation(op: &Operation) -> Value {
    let (state, message) = match &op.state {
        OperationState::Running => ("running", None),
        OperationState::Complete => ("complete", None),
        OperationState::Failed(reason) => ("failed", Some(reason)),
        OperationState::Cancelled => ("cancelled", None),
    };
    json!({"client": op.client, "id": op.id, "name": op.name, "state": state, "message": message})
}

fn suggestion(s: &Suggestion) -> Value {
    fn by_camera<T>(values: &BTreeMap<CameraName, T>, value: impl Fn(&T) -> Value) -> Value {
        values
            .iter()
            .map(|(name, v)| (name.to_string(), value(v)))
            .collect()
    }
    match s {
        Suggestion::LowerRate(rate) => json!({"lower-rate": rate}),
        Suggestion::ShorterExposure(times) => {
            json!({"shorter-exposure": by_camera(times, |v| json!(v))})
        }
        Suggestion::SmallerRegion(regions) => json!({"smaller-region": by_camera(regions,
            |r| json!(r.to_array().map(|v| v.to_string())))}),
    }
}

pub(crate) fn status(s: &Status, limits: &Value, unclaimed_epoch: Option<u64>) -> Value {
    let cameras = match &s.cameras {
        CameraState::Unverified(reason) => json!({"state": "Unverified", "message": reason}),
        CameraState::Previewing(camera) => {
            json!({"state": "Previewing", "camera": camera.as_str()})
        }
        state => json!({"state": format!("{state:?}")}),
    };
    let file = match &s.file {
        FileState::Known => json!({"state": "Known"}),
        FileState::NotSynced(reason) => json!({"state": "NotSynced", "message": reason}),
        FileState::Unknown(reason) => json!({"state": "Unknown", "message": reason}),
    };
    json!({
        "version": counter(s.version.run, s.version.number), "phase": format!("{:?}", s.phase),
        "unclaimed_epoch": unclaimed_epoch.map(|epoch| epoch.to_string()),
        "limits": limits, "controller": s.controller, "cameras": cameras, "revision": s.revision,
        "applied": draft(&s.applied), "rounded": errors(&s.rounded),
        "draft": draft(&s.draft), "saved": draft(&s.saved), "file": file,
        "has_unapplied_changes": s.has_unapplied_changes, "has_unsaved_changes": s.has_unsaved_changes,
        "invalid": errors(&s.invalid), "waiting_for_input": s.waiting_for_input,
        "operation": s.operation.as_ref().map(operation),
        "last_apply": s.last_apply.as_ref().map(|a|json!({
            "changes": a.changes.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "message": a.result.to_string()})),
        "conflict": s.conflict.as_ref().map(|c|json!({"errors": errors(&c.errors),
            "highest_rate_hz": c.highest_rate_hz,
            "suggestions": c.suggestions.iter().map(suggestion).collect::<Vec<_>>()}))
    })
}

pub(crate) fn limits(limits: &cam_recorder_tuning::Limits) -> Value {
    let range = |r: cam_recorder_tuning::SettingRange| {
        json!({
            "lowest": r.lowest, "highest": r.highest, "step": r.step
        })
    };
    let cameras: Value = limits.cameras.iter().map(|(name, c)| {
        (name.to_string(), json!({
            "pixel_formats": c.pixel_formats.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "offset_x": range(c.offset_x), "offset_y": range(c.offset_y),
            "width": range(c.width), "height": range(c.height),
            "exposure_time_us": range(c.exposure_time_us), "gain_db": range(c.gain_db),
            "black_level": range(c.black_level), "gamma": range(c.gamma)
        }))
    }).collect();
    json!({
        "frame_rate_hz": range(limits.frame_rate_hz),
        "max_window_frames": SegmentWindow::MAX_FRAMES,
        "cameras": cameras
    })
}
