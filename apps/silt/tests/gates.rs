#![cfg(unix)]
#![allow(clippy::too_many_lines)]

mod common;

#[path = "gates/gate1_ingest.rs"]
mod gate1_ingest;
#[path = "gates/gate2_purge.rs"]
mod gate2_purge;
#[path = "gates/gate3_spoof.rs"]
mod gate3_spoof;
#[path = "gates/gate4_cross.rs"]
mod gate4_cross;
#[path = "gates/gate5_index.rs"]
mod gate5_index;
#[path = "gates/gate_extras.rs"]
mod gate_extras;
