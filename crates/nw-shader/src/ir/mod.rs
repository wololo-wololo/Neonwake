// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see RPS5E_PROVENANCE.json.

//! Analyses over decoded programs.

pub mod branch;
pub mod cfg;

pub use branch::{BranchResolver, Gen5BranchResolver};
pub use cfg::{BlockRange, ControlFlowGraph};
