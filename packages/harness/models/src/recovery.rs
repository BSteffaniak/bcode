//! Optional recovery evidence interface. Discovery and validation confer no authority.
//! Absence is unsupported; an ordinary `close` acknowledgement is never release evidence.

/// Recovery envelope version. Unknown versions fail closed.
pub const HARNESS_RECOVERY_SCHEMA_VERSION: u16 = 1;
