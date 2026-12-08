use serde::Deserialize;

/// ドライブのリードオフセット。`"auto"` か整数（サンプル数）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveOffset {
    Auto,
    Samples(i32),
}

impl<'de> Deserialize<'de> for DriveOffset {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Int(i32),
            Str(String),
        }
        match Raw::deserialize(deserializer) {
            // 照合の探索範囲（`cd::crctable::MAX_OFFSET`）の外は当てられない（D-83）
            Ok(Raw::Int(n)) if n.unsigned_abs() <= crate::crctable::MAX_OFFSET.unsigned_abs() => {
                Ok(DriveOffset::Samples(n))
            }
            Ok(Raw::Int(n)) => Err(serde::de::Error::custom(format!(
                "drive_offset は ±{} サンプルの範囲: {n}",
                crate::crctable::MAX_OFFSET
            ))),
            Ok(Raw::Str(s)) if s == "auto" => Ok(DriveOffset::Auto),
            Ok(Raw::Str(s)) => Err(serde::de::Error::custom(format!(
                "drive_offset は \"auto\" または整数（サンプル数）: {s:?}"
            ))),
            Err(_) => Err(serde::de::Error::custom(
                "drive_offset は \"auto\" または整数（サンプル数）",
            )),
        }
    }
}
