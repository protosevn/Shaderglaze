//! Describes to PipeWire which kinds of video and buffers we take.

use glaze_render::{FormatModifier, PixelFormat};
use pipewire::spa;
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::VideoFormat;
use spa::pod::deserialize::PodDeserializer;
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
use spa::sys;
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

/// Screen capture formats, which the renderer can use as they are.
const SCREEN: [VideoFormat; 4] = [
    VideoFormat::BGRx,
    VideoFormat::RGBx,
    VideoFormat::BGRA,
    VideoFormat::RGBA,
];

/// Camera formats, which are converted on the way in.
const CAMERA: [VideoFormat; 10] = [
    VideoFormat::BGRx,
    VideoFormat::RGBx,
    VideoFormat::BGRA,
    VideoFormat::RGBA,
    VideoFormat::YUY2,
    VideoFormat::UYVY,
    VideoFormat::NV12,
    VideoFormat::I420,
    VideoFormat::RGB,
    VideoFormat::BGR,
];

const MAX_SIZE: u32 = 16384;

/// A serialised parameter. PipeWire wants raw pointers into these.
pub(crate) struct Param(Vec<u8>);

impl Param {
    fn new(kind: SpaTypes, id: ParamType, properties: Vec<Property>) -> Self {
        let object = Value::Object(Object {
            type_: kind.as_raw(),
            id: id.as_raw(),
            properties,
        });
        let (cursor, _) = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &object)
            .expect("writing to memory cannot fail");
        Self(cursor.into_inner())
    }

    pub fn pod(&self) -> &Pod {
        Pod::from_bytes(&self.0).expect("was serialised just now")
    }
}

/// Offers for a screen or window, best first. `importable` may be empty to
/// only get frames in memory.
pub(crate) fn screen_offers(importable: &[FormatModifier]) -> Vec<Param> {
    let mut offers = Vec::new();
    for format in SCREEN {
        // DRM has separate codes with and without alpha. The renderer ignores
        // alpha, so both open the same way.
        let fourcc = crate::convert::direct(format).map(PixelFormat::fourcc);
        let modifiers: Vec<u64> = importable
            .iter()
            .filter(|f| Some(f.fourcc) == fourcc)
            .map(|f| f.modifier)
            .collect();
        if !modifiers.is_empty() {
            offers.push(video(&[format], Some(&modifiers)));
        }
    }
    offers.push(video(&SCREEN, None));
    offers
}

pub(crate) fn camera_offers() -> Vec<Param> {
    vec![video(&CAMERA, None), motion_jpeg()]
}

/// Settles on one of the modifiers both sides support.
pub(crate) fn fixed(format: VideoFormat, modifier: u64) -> Param {
    video(&[format], Some(&[modifier]))
}

fn video(formats: &[VideoFormat], modifiers: Option<&[u64]>) -> Param {
    let mut properties = common(MediaSubtype::Raw);
    let ids: Vec<Id> = formats.iter().map(|f| Id(f.as_raw())).collect();
    properties.push(property(
        FormatProperties::VideoFormat,
        Value::Choice(ChoiceValue::Id(one_of(ids[0], ids))),
    ));
    if let Some(modifiers) = modifiers {
        let values: Vec<i64> = modifiers.iter().map(|&m| m as i64).collect();
        let (value, extra) = match values[..] {
            [only] => (Value::Long(only), PropertyFlags::empty()),
            _ => (
                Value::Choice(ChoiceValue::Long(one_of(values[0], values))),
                // The producer has to test them before one can be chosen.
                PropertyFlags::DONT_FIXATE,
            ),
        };
        properties.push(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY | extra,
            value,
        });
    }
    Param::new(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        properties,
    )
}

fn motion_jpeg() -> Param {
    Param::new(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        common(MediaSubtype::Mjpg),
    )
}

fn common(subtype: MediaSubtype) -> Vec<Property> {
    let size = |width, height| Rectangle { width, height };
    let rate = |num| Fraction { num, denom: 1 };
    vec![
        property(
            FormatProperties::MediaType,
            Value::Id(Id(MediaType::Video.as_raw())),
        ),
        property(
            FormatProperties::MediaSubtype,
            Value::Id(Id(subtype.as_raw())),
        ),
        property(
            FormatProperties::VideoSize,
            Value::Choice(ChoiceValue::Rectangle(range(
                size(1920, 1080),
                size(1, 1),
                size(MAX_SIZE, MAX_SIZE),
            ))),
        ),
        // Zero stands for "whenever something changes".
        property(
            FormatProperties::VideoFramerate,
            Value::Choice(ChoiceValue::Fraction(range(rate(60), rate(0), rate(1000)))),
        ),
    ]
}

/// The modifiers a producer offers in a format that is not settled yet, its
/// favourite first.
pub(crate) fn offered_modifiers(format: &Pod) -> Vec<u64> {
    let Ok((_, Value::Object(object))) = PodDeserializer::deserialize_any_from(format.as_bytes())
    else {
        return Vec::new();
    };
    let modifier = object
        .properties
        .into_iter()
        .find(|p| p.key == FormatProperties::VideoModifier.as_raw())
        .map(|p| p.value);
    let values = match modifier {
        Some(Value::Long(only)) => vec![only],
        Some(Value::Choice(ChoiceValue::Long(Choice(_, choice)))) => match choice {
            ChoiceEnum::None(only) => vec![only],
            ChoiceEnum::Enum {
                default,
                alternatives,
            } => std::iter::once(default).chain(alternatives).collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    values.into_iter().map(|v| v as u64).collect()
}

/// Which kinds of memory to allocate, and that we want to know about cropping.
pub(crate) fn buffer_params(dmabuf: bool) -> Vec<Param> {
    let kinds = if dmabuf {
        1 << sys::SPA_DATA_DmaBuf
    } else {
        (1 << sys::SPA_DATA_MemFd) | (1 << sys::SPA_DATA_MemPtr)
    };
    let raw = |key, value| Property {
        key,
        flags: PropertyFlags::empty(),
        value,
    };
    vec![
        Param::new(
            SpaTypes::ObjectParamBuffers,
            ParamType::Buffers,
            vec![raw(
                sys::SPA_PARAM_BUFFERS_dataType,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags {
                        default: kinds,
                        flags: vec![],
                    },
                ))),
            )],
        ),
        Param::new(
            SpaTypes::ObjectParamMeta,
            ParamType::Meta,
            vec![
                raw(
                    sys::SPA_PARAM_META_type,
                    Value::Id(Id(sys::SPA_META_VideoCrop)),
                ),
                raw(
                    sys::SPA_PARAM_META_size,
                    Value::Int(size_of::<sys::spa_meta_region>() as i32),
                ),
            ],
        ),
    ]
}

fn property(key: FormatProperties, value: Value) -> Property {
    Property {
        key: key.as_raw(),
        flags: PropertyFlags::empty(),
        value,
    }
}

fn one_of<T: spa::pod::CanonicalFixedSizedPod>(default: T, alternatives: Vec<T>) -> Choice<T> {
    Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Enum {
            default,
            alternatives,
        },
    )
}

fn range<T: spa::pod::CanonicalFixedSizedPod>(default: T, min: T, max: T) -> Choice<T> {
    Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Range { default, min, max },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn importable(modifiers: &[u64]) -> Vec<FormatModifier> {
        modifiers
            .iter()
            .map(|&modifier| FormatModifier {
                fourcc: PixelFormat::Bgrx.fourcc(),
                modifier,
            })
            .collect()
    }

    #[test]
    fn dmabufs_are_offered_first_and_memory_always() {
        let offers = screen_offers(&importable(&[9, 1, 0]));
        // Two pixel layouts match the code, with and without alpha.
        assert_eq!(offers.len(), 3);
        assert_eq!(offered_modifiers(offers[0].pod()), [9, 9, 1, 0]);
        assert!(offered_modifiers(offers[2].pod()).is_empty());
        assert_eq!(screen_offers(&[]).len(), 1);
    }

    #[test]
    fn a_settled_modifier_is_read_back() {
        let offer = fixed(VideoFormat::BGRx, u64::MAX);
        assert_eq!(offered_modifiers(offer.pod()), [u64::MAX]);
    }
}
