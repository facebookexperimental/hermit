/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Auditable runs: `hermit run --audit=DIR` and `hermit reproduce DIR`.
//!
//! An audited run is a strict image run whose whole output is recorded by
//! digest, so that anyone holding the record can rerun it and check the
//! result. `DIR` receives:
//!
//! - `step.json`, the step record (`hermit-recording-manifest/v5`, kind
//!   `audited`): the inputs, the Hermit binary's digest and the source
//!   revision its build embedded, and the result;
//! - `listing.json`, the output listing (`hermit-output-listing/v1`): one
//!   entry per path the guest could write, captured after the guest exits and
//!   before teardown. The guest's root is the run's overlay over the image
//!   tree, writable everywhere but `/proc` and `/dev`, so that is every path
//!   of the root but those two: the image's files as the run left them, the
//!   guest's writes included and its deletions absent (`/tmp`, `/outbox` and
//!   each tmpfs `--mount` among them);
//! - `execution.json` (`hermit-step-execution/v1`): the facts about this one
//!   execution that are not part of the step, such as its start time and the
//!   host's capabilities;
//! - `objects/sha256/<hex>`: the guest's stdout and stderr and every file it
//!   left under `/outbox`, each named by its SHA-256.
//!
//! The step ID is the SHA-256 of `step.json`'s bytes, and `listing.json`'s
//! SHA-256 is the listing digest the record names, so both can be checked
//! with `sha256sum`. Both files are canonical JSON ([`canonical_json`]).

pub(crate) mod capture;
pub(crate) mod listing;
pub(crate) mod objects;
pub(crate) mod record;
pub(crate) mod reproduce;

use detcore::Digest;
use hermit::Error;
use serde::Serialize;

/// `value` as canonical JSON: object keys sorted by their bytes, no
/// whitespace, strings escaped as `serde_json` escapes them. The sort is done
/// here rather than left to `serde_json`'s map, whose order depends on a
/// cargo feature another crate in the build may enable.
pub(crate) fn canonical_json(value: &serde_json::Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &serde_json::Value, out: &mut String) {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// The canonical JSON bytes of `value` ([`canonical_json`]).
pub(crate) fn canonical_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    let value = serde_json::to_value(value)?;
    Ok(canonical_json(&value).into_bytes())
}

/// The SHA-256 of `value`'s canonical JSON bytes.
pub(crate) fn canonical_digest<T: Serialize>(value: &T) -> Result<Digest, Error> {
    Ok(Digest::new(&canonical_bytes(value)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_json_sorts_keys_by_bytes_at_every_depth_and_has_no_whitespace() {
        let value = serde_json::json!({
            "b": [{"z": 1, "a": "x y"}],
            "a": null,
            "B": {"k": true, "j": -2},
            "é": "\u{1}",
        });
        assert_eq!(
            canonical_json(&value),
            r#"{"B":{"j":-2,"k":true},"a":null,"b":[{"a":"x y","z":1}],"é":"\u0001"}"#
        );
    }

    #[test]
    fn the_canonical_digest_ignores_field_order() {
        #[derive(Serialize)]
        struct Forward {
            a: u32,
            b: u32,
        }
        #[derive(Serialize)]
        struct Backward {
            b: u32,
            a: u32,
        }
        assert_eq!(
            canonical_digest(&Forward { a: 1, b: 2 }).unwrap(),
            canonical_digest(&Backward { b: 2, a: 1 }).unwrap()
        );
        assert_ne!(
            canonical_digest(&Forward { a: 1, b: 2 }).unwrap(),
            canonical_digest(&Forward { a: 2, b: 1 }).unwrap()
        );
    }
}
