//! Reserved names and bounds that blocks and task reruns bring.

pub const PREV_INPUT: &str = "prev";
pub const ROUND_INPUT: &str = "round";
pub const LOOP_INPUTS: [&str; 2] = [PREV_INPUT, ROUND_INPUT];

pub const MAX_RETRY: u32 = 10;
