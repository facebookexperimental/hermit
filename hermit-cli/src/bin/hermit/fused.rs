/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The window of `:hermit-fused`, the Hermit that is linked above its guests'
//! addresses and so can run them in its own process (`hermit::kvm_processor`).

use std::fs::File;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::anyhow;
use hermit::Error;
use hermit::kvm_processor::GuestWindow;
use hermit::kvm_processor::KvmProcessor;
use reverie_kvm::KvmBackend;
use reverie_window_core::processor::Processors;
use reverie_window_core::processor::traps_cpuid;
use reverie_window_core::window::PLACEMENT;
use reverie_window_core::window::WINDOW_END;

/// This process's window.
pub static WINDOW: ThisProcess = ThisProcess(OnceLock::new());

/// The processors of this process's window, once it is reserved.
pub struct ThisProcess(OnceLock<Arc<Processors>>);

impl GuestWindow for ThisProcess {
    fn refusal(&self) -> Option<String> {
        if !traps_cpuid() {
            return Some(
                "this host can't stop a guest at a CPUID instruction, so Hermit couldn't answer \
                 it; drop --kvm-processor=window, or use a host whose processor and kernel can \
                 (`cpuid_fault` among the flags in /proc/cpuinfo)"
                    .to_owned(),
            );
        }
        let maps = match std::fs::read_to_string("/proc/self/maps") {
            Ok(maps) => maps,
            Err(error) => return Some(format!("cannot read /proc/self/maps: {error}")),
        };
        let mapping = hermit::kvm_processor::mapping_below(&maps, WINDOW_END)?;
        Some(format!(
            "this process has something of its own among its guests' addresses, which end at \
             {WINDOW_END:#x}: `{mapping}`. Linux puts mappings there under an unlimited stack \
             limit, so start hermit with a finite one, such as `ulimit -s 8192`"
        ))
    }

    fn reserve(&self, one_at_a_time: bool) -> Result<(), Error> {
        let mut processors = Processors::new()
            .map_err(|error| anyhow!("cannot run guests in this process: {error}"))?;
        if one_at_a_time {
            processors = processors.one_at_a_time();
        }
        self.0
            .set(Arc::new(processors))
            .map_err(|_| anyhow!("this process has reserved its window already"))
    }

    fn backend(
        &self,
        processor: KvmProcessor,
        memory: usize,
        stdin: Option<File>,
    ) -> Result<KvmBackend, Error> {
        match processor {
            KvmProcessor::Kvm => KvmBackend::new_placed(memory, PLACEMENT, stdin),
            KvmProcessor::Window => {
                let processors = self
                    .0
                    .get()
                    .ok_or_else(|| anyhow!("nothing reserved this process's window"))?;
                KvmBackend::new_hosted(memory, PLACEMENT, stdin, processors.clone())
            }
        }
        .map_err(|error| anyhow!("failed to initialize reverie-kvm: {error}"))
    }
}
