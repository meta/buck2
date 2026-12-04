/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#[cfg(test)]
use std::env::consts::ARCH;

use dupe::Dupe;

/// NOTE: those structs don't need to maintain wire compatibility, we use them only with matching
/// writer & reader. The exception is `execution_isa`, added after some readers were already
/// deployed against separately installed miniperf binaries: decoding tolerates its absence
/// (reported as an empty, i.e. unknown, ISA) so a version skew degrades to no ISA rather than
/// failing the action.
#[derive(serde::Serialize, Clone)]
pub struct MiniperfOutput {
    pub raw_exit_code: Result<i32, String>,
    pub counters: Result<MiniperfCounters, String>,
    pub execution_isa: String,
}

impl<'de> serde::Deserialize<'de> for MiniperfOutput {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        enum Field {
            RawExitCode,
            Counters,
            ExecutionIsa,
        }

        impl<'de> serde::Deserialize<'de> for Field {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                struct FieldVisitor;

                impl serde::de::Visitor<'_> for FieldVisitor {
                    type Value = Field;

                    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                        formatter.write_str("`raw_exit_code`, `counters` or `execution_isa`")
                    }

                    fn visit_str<E>(self, value: &str) -> Result<Field, E>
                    where
                        E: serde::de::Error,
                    {
                        match value {
                            "raw_exit_code" => Ok(Field::RawExitCode),
                            "counters" => Ok(Field::Counters),
                            "execution_isa" => Ok(Field::ExecutionIsa),
                            _ => Err(serde::de::Error::unknown_field(
                                value,
                                &["raw_exit_code", "counters", "execution_isa"],
                            )),
                        }
                    }
                }

                deserializer.deserialize_identifier(FieldVisitor)
            }
        }

        struct MiniperfOutputVisitor;

        impl<'de> serde::de::Visitor<'de> for MiniperfOutputVisitor {
            type Value = MiniperfOutput;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("struct MiniperfOutput")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<MiniperfOutput, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let raw_exit_code = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                let counters = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
                // Older writers end here; a missing ISA is unknown, not an error.
                let execution_isa = match seq.next_element::<String>() {
                    Ok(Some(isa)) => isa,
                    Ok(None) | Err(_) => String::new(),
                };
                Ok(MiniperfOutput {
                    raw_exit_code,
                    counters,
                    execution_isa,
                })
            }

            fn visit_map<A>(self, mut map: A) -> Result<MiniperfOutput, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut raw_exit_code = None;
                let mut counters = None;
                let mut execution_isa = None;
                while let Some(key) = map.next_key()? {
                    match key {
                        Field::RawExitCode => {
                            raw_exit_code = Some(map.next_value()?);
                        }
                        Field::Counters => {
                            counters = Some(map.next_value()?);
                        }
                        Field::ExecutionIsa => {
                            execution_isa = Some(map.next_value()?);
                        }
                    }
                }
                Ok(MiniperfOutput {
                    raw_exit_code: raw_exit_code
                        .ok_or_else(|| serde::de::Error::missing_field("raw_exit_code"))?,
                    counters: counters
                        .ok_or_else(|| serde::de::Error::missing_field("counters"))?,
                    execution_isa: execution_isa.unwrap_or_default(),
                })
            }
        }

        deserializer.deserialize_struct(
            "MiniperfOutput",
            &["raw_exit_code", "counters", "execution_isa"],
            MiniperfOutputVisitor,
        )
    }
}

#[derive(
    serde::Serialize,
    serde::Deserialize,
    Copy,
    Clone,
    Dupe,
    PartialEq,
    Debug,
    Default
)]
pub struct MiniperfCounters {
    /// Total instructions executed.
    pub user_instructions: MiniperfCounter,
    pub kernel_instructions: MiniperfCounter,
}

impl MiniperfOutput {
    // Capacity for the happy-path record on supported Linux execution ISAs.
    pub const EXPECTED_CAPACITY: usize = 75;
}

/// The fields here come straight out of `perf_event_open`. The count is
#[derive(
    serde::Serialize,
    serde::Deserialize,
    Copy,
    Clone,
    Dupe,
    PartialEq,
    Debug,
    Default
)]
pub struct MiniperfCounter {
    /// Value of the counter.
    pub count: u64,
    /// Time this counter was active, in ns. Equals time_running unless multiplexing happens.
    pub time_enabled: u64,
    /// Time the measured processes were running, in ns.
    pub time_running: u64,
}

impl MiniperfCounter {
    /// Return the count, adjusted for multiplexing.
    pub fn adjusted_count(&self) -> u64 {
        if self.time_enabled == self.time_running {
            return self.count;
        }

        let ratio = self.time_enabled as f64 / self.time_running as f64;
        (self.count as f64 * ratio) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_adjusted_count() {
        assert_eq!(
            MiniperfCounter {
                count: 123,
                time_enabled: 100,
                time_running: 100
            }
            .adjusted_count(),
            123
        );

        assert_eq!(
            MiniperfCounter {
                count: 123,
                time_enabled: 100,
                time_running: 50
            }
            .adjusted_count(),
            246
        );
    }

    #[test]
    fn test_decodes_output_from_older_miniperf() {
        #[derive(serde::Serialize)]
        struct LegacyMiniperfOutput {
            raw_exit_code: Result<i32, String>,
            counters: Result<MiniperfCounters, String>,
        }

        let legacy = LegacyMiniperfOutput {
            raw_exit_code: Ok(0),
            counters: Ok(MiniperfCounters {
                user_instructions: MiniperfCounter {
                    count: 42,
                    time_enabled: 100,
                    time_running: 100,
                },
                kernel_instructions: MiniperfCounter {
                    count: 1,
                    time_enabled: 100,
                    time_running: 100,
                },
            }),
        };
        let bytes = bincode::serde::encode_to_vec(&legacy, bincode::config::legacy()).unwrap();
        let (output, _) = bincode::serde::decode_from_slice::<MiniperfOutput, _>(
            &bytes,
            bincode::config::legacy(),
        )
        .unwrap();

        assert_eq!(output.raw_exit_code, Ok(0));
        assert_eq!(output.execution_isa, "");
    }

    #[test]
    fn test_expected_size() {
        let max_counter = MiniperfCounter {
            count: u64::MAX,
            time_enabled: u64::MAX,
            time_running: u64::MAX,
        };
        let output = MiniperfOutput {
            raw_exit_code: Ok(i32::MAX),
            counters: Ok(MiniperfCounters {
                user_instructions: max_counter,
                kernel_instructions: max_counter,
            }),
            execution_isa: ARCH.to_owned(),
        };

        assert!(
            bincode::serde::encode_to_vec(&output, bincode::config::legacy())
                .unwrap()
                .len()
                <= MiniperfOutput::EXPECTED_CAPACITY
        );
    }
}
