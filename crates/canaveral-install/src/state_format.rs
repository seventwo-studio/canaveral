use serde::{Deserialize, Serialize};
use std::fmt;

/// The on-disk formats a release reads and writes: the SQLite schema, the
/// Raft log entry encoding and the snapshot stream. A release can open state
/// only when all three match, so upgrades compare them together.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StateFormat {
    pub schema: u32,
    pub raft: u32,
    pub snapshot: String,
}

impl StateFormat {
    /// Parses the line `canaverald --state-format-version` prints, without
    /// its trailing newline: `schema=N raft=N snapshot=TAG`.
    pub fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split(' ');
        let mut field = |key: &str| fields.next()?.strip_prefix(key)?.strip_prefix('=');
        let schema = decimal(field("schema")?)?;
        let raft = decimal(field("raft")?)?;
        let snapshot = field("snapshot")?.to_owned();
        if fields.next().is_some() {
            return None;
        }
        let format = Self {
            schema,
            raft,
            snapshot,
        };
        format.valid().then_some(format)
    }

    pub(crate) fn valid(&self) -> bool {
        self.schema > 0
            && self.raft > 0
            && (1..=16).contains(&self.snapshot.len())
            && self
                .snapshot
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
    }
}

impl fmt::Display for StateFormat {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "schema={} raft={} snapshot={}",
            self.schema, self.raft, self.snapshot
        )
    }
}

fn decimal(value: &str) -> Option<u32> {
    if value.is_empty() || value.len() > 10 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|number| *number > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_format_line_carries_schema_raft_and_snapshot() {
        let format = StateFormat::parse("schema=8 raft=5 snapshot=CNVSNP03").unwrap();
        assert_eq!(
            format,
            StateFormat {
                schema: 8,
                raft: 5,
                snapshot: "CNVSNP03".into(),
            }
        );
        assert_eq!(format.to_string(), "schema=8 raft=5 snapshot=CNVSNP03");
        for line in [
            "8",
            "schema=8 raft=5",
            "schema=8 raft=5 snapshot=CNVSNP03 extra=1",
            "schema=0 raft=5 snapshot=CNVSNP03",
            "schema=8 raft=05x snapshot=CNVSNP03",
            "raft=5 schema=8 snapshot=CNVSNP03",
            "schema=8 raft=5 snapshot=",
            "schema=8 raft=5 snapshot=cnvsnp03",
            "schema=8  raft=5 snapshot=CNVSNP03",
        ] {
            assert_eq!(StateFormat::parse(line), None, "{line}");
        }
    }
}
