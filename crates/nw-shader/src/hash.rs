// SPDX-License-Identifier: GPL-2.0-only

//! Hash collections with fixed keys, so that iteration order, and therefore
//! compiler output, is the same on every run.

use std::hash::{BuildHasherDefault, DefaultHasher};

pub type BuildHasher = BuildHasherDefault<DefaultHasher>;
pub type HashMap<K, V> = std::collections::HashMap<K, V, BuildHasher>;
pub type HashSet<K> = std::collections::HashSet<K, BuildHasher>;
