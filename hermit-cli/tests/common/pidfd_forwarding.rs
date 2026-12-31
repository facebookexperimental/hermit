/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Keep the pidfd spelling adapter complete when Reverie's Guest gains methods.

use std::collections::BTreeSet;

use quote::ToTokens;
use syn::ImplItem;
use syn::Item;
use syn::ItemImpl;
use syn::ItemTrait;
use syn::Path;
use syn::TraitItem;
use syn::Type;
use syn::token::For;
use syn::token::Not;

// The initialized Reverie gitlink is the source input, as for the loader
// fixtures in first_instruction_cpuid. The repository pin check binds it to
// Cargo's Reverie revision. Embedding both files keeps the pinned-root test
// independent of runtime source paths, Cargo, and Git.
const GUEST_SOURCE: &str = include_str!("../../../reverie/reverie/src/guest.rs");
const ADAPTER_SOURCE: &str = include_str!("../../../detcore/src/pidfd_self.rs");

fn guest_trait() -> ItemTrait {
    let file = syn::parse_file(GUEST_SOURCE).expect("parse the pinned Guest source");
    let mut guests = file.items.into_iter().filter_map(|item| match item {
        Item::Trait(item) if item.ident == "Guest" => Some(item),
        _ => None,
    });
    let guest = guests.next().expect("the pinned source defines Guest");
    assert!(guests.next().is_none(), "ambiguous Guest trait source");
    guest
}

/// The trait an `impl Trait for Type` names. syn 2 spells that header
/// `(Option<Token![!]>, Path, Token![for])` and syn 3 `(Path, Token![for])`;
/// Cargo builds this test with syn 2, and Meta's internal Buck build with syn 3.
trait ImplementedTrait {
    fn trait_path(&self) -> &Path;
}

impl ImplementedTrait for (Option<Not>, Path, For) {
    fn trait_path(&self) -> &Path {
        &self.1
    }
}

impl ImplementedTrait for (Path, For) {
    fn trait_path(&self) -> &Path {
        &self.0
    }
}

fn physical_spelling_impl() -> ItemImpl {
    let file = syn::parse_file(ADAPTER_SOURCE).expect("parse PhysicalSpelling source");
    let mut adapters = file.items.into_iter().filter_map(|item| {
        let Item::Impl(item) = item else {
            return None;
        };
        let guest = item.trait_.as_ref().is_some_and(|header| {
            header
                .trait_path()
                .segments
                .last()
                .is_some_and(|part| part.ident == "Guest")
        });
        let adapter = matches!(item.self_ty.as_ref(), Type::Path(path)
            if path.path.segments.last().is_some_and(|part| part.ident == "PhysicalSpelling"));
        (guest && adapter).then_some(item)
    });
    let adapter = adapters.next().expect("PhysicalSpelling implements Guest");
    assert!(adapters.next().is_none(), "ambiguous PhysicalSpelling impl");
    adapter
}

fn forwarding_difference(
    guest: &ItemTrait,
    adapter: &ItemImpl,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut required = BTreeSet::new();
    for item in &guest.items {
        match item {
            TraitItem::Fn(method) => {
                assert!(required.insert(method.sig.ident.to_string()));
                if method.sig.ident == "into_guest" {
                    // This default must wrap the adapter itself. Forwarding it
                    // to inner would discard pidfd respelling. Apart from the
                    // temporary task_umask and exec handoff exceptions below,
                    // this is the only
                    // default deliberately inherited; every other default is
                    // included in the required set, including future ones.
                    let body = method.default.as_ref().expect("into_guest has a default");
                    assert_eq!(
                        body.to_token_stream().to_string(),
                        quote::quote!({ IntoGuest::new(self) }).to_string(),
                        "reconsider the into_guest exception when its default changes"
                    );
                }
            }
            TraitItem::Const(_) | TraitItem::Type(_) => {}
            _ => panic!("opaque Guest trait item cannot be audited for forwarding"),
        }
    }
    assert!(
        required.remove("into_guest"),
        "the default exception must exist"
    );
    // Temporary, self-expiring: Reverie may publish these methods before
    // Detcore's forwarders can compile against the pin. Token-pin each
    // refusing default, and fail once the adapter defines the method, so
    // the pin can't forget to delete the exception. Each method is excused
    // on its own, so a changed default turns only that method red again.
    let pending: Vec<(&str, &str)> = [
        (
            "task_umask",
            quote::quote!({ Err(crate::FactError::NotProvided) }).to_string(),
            "task_umask is forwarded now; delete its temporary exception",
        ),
        (
            "exec_handoff_supported",
            quote::quote!({ None }).to_string(),
            "the exec handoff is forwarded now; delete its temporary exception",
        ),
        (
            "set_exec_handoff",
            quote::quote!({ Err(Errno::ENOSYS) }).to_string(),
            "the exec handoff is forwarded now; delete its temporary exception",
        ),
        (
            "set_exec_filter_install_answer",
            quote::quote!({ Err(Errno::ENOSYS) }).to_string(),
            "the exec handoff is forwarded now; delete its temporary exception",
        ),
    ]
    .into_iter()
    .filter(|(name, default, _)| {
        guest.items.iter().any(|item| {
            matches!(item, TraitItem::Fn(method) if method.sig.ident == name
                && method.default.as_ref().is_some_and(|body|
                    body.to_token_stream().to_string() == *default))
        })
    })
    .map(|(name, _, expired)| (name, expired))
    .collect();

    let mut implemented = BTreeSet::new();
    for item in &adapter.items {
        match item {
            ImplItem::Fn(method) => {
                assert!(implemented.insert(method.sig.ident.to_string()));
            }
            ImplItem::Const(_) | ImplItem::Type(_) => {}
            _ => panic!("opaque PhysicalSpelling item cannot be audited for forwarding"),
        }
    }
    for (name, expired) in pending {
        assert!(!implemented.contains(name), "{expired}");
        required.remove(name);
    }
    (
        required.difference(&implemented).cloned().collect(),
        implemented.difference(&required).cloned().collect(),
    )
}

#[test]
fn physical_spelling_covers_the_pinned_guest_methods() {
    let guest = guest_trait();
    let adapter = physical_spelling_impl();
    let (missing, unexpected) = forwarding_difference(&guest, &adapter);
    assert!(
        missing.is_empty() && unexpected.is_empty(),
        "PhysicalSpelling forwarding differs from pinned Guest: missing {missing:?}, unexpected {unexpected:?}"
    );

    // A removed defaulted method still compiles, but silently loses the
    // backend's typed refusal. Remove the real method from the parsed impl,
    // rather than changing an expected-name list or constructing a toy impl.
    let omitted = "take_unsupported_refusal";
    assert!(guest.items.iter().any(|item| matches!(item,
        TraitItem::Fn(method) if method.sig.ident == omitted && method.default.is_some()
    )));
    let mut incomplete = adapter.clone();
    incomplete
        .items
        .retain(|item| !matches!(item, ImplItem::Fn(method) if method.sig.ident == omitted));
    assert_eq!(
        forwarding_difference(&guest, &incomplete),
        (BTreeSet::from([omitted.to_owned()]), BTreeSet::new()),
        "a real omitted defaulted forwarder must be diagnosed by name"
    );

    // Trait growth must change the required set even though adding a default
    // needs no corresponding impl change to compile.
    let mut grown = guest.clone();
    grown.items.push(syn::parse_quote! {
        fn future_guest_default(&self) -> bool { false }
    });
    assert_eq!(
        forwarding_difference(&grown, &adapter),
        (
            BTreeSet::from(["future_guest_default".to_owned()]),
            BTreeSet::new()
        ),
        "a new defaulted Guest method must require an explicit forwarder"
    );

    // The temporary task_umask window: accepted only while unforwarded,
    // and another method's omission stays red by name inside it.
    let mut pending = guest.clone();
    if !pending.items.iter().any(|item| {
        matches!(item,
        TraitItem::Fn(method) if method.sig.ident == "task_umask")
    }) {
        pending.items.push(syn::parse_quote! {
            fn task_umask(&self, _tid: Pid) -> Result<u16, crate::FactError> {
                Err(crate::FactError::NotProvided)
            }
        });
    }
    assert_eq!(
        forwarding_difference(&pending, &adapter),
        (BTreeSet::new(), BTreeSet::new())
    );
    assert_eq!(
        forwarding_difference(&pending, &incomplete),
        (BTreeSet::from([omitted.to_owned()]), BTreeSet::new()),
        "the window must not hide another omission"
    );
    let mut changed = pending.clone();
    for item in &mut changed.items {
        if let TraitItem::Fn(method) = item
            && method.sig.ident == "task_umask"
        {
            method.default = Some(syn::parse_quote!({ Ok(0o022) }));
        }
    }
    assert_eq!(
        forwarding_difference(&changed, &adapter),
        (BTreeSet::from(["task_umask".to_owned()]), BTreeSet::new()),
        "the window must close when task_umask's default changes"
    );
    let mut forwarded = adapter.clone();
    forwarded.items.push(syn::parse_quote! {
        fn task_umask(&self, tid: Pid) -> Result<u16, crate::FactError> {
            self.inner.task_umask(tid)
        }
    });
    let expired = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        forwarding_difference(&pending, &forwarded)
    }))
    .expect_err("the exception must fail once the forwarder exists");
    assert_eq!(
        expired.downcast_ref::<String>().map(String::as_str),
        Some("task_umask is forwarded now; delete its temporary exception")
    );

    // The temporary exec handoff window, with the same controls as the
    // umask one: accepted only while unforwarded, another omission stays
    // red by name inside it, and each method's window closes on its own
    // when its default or its forwarder changes.
    let mut pending = guest.clone();
    for (name, method) in [
        (
            "exec_handoff_supported",
            syn::parse_quote! {
                fn exec_handoff_supported(&self) -> Option<ExecHandoffSite> { None }
            },
        ),
        (
            "set_exec_handoff",
            syn::parse_quote! {
                fn set_exec_handoff(&mut self, _bytes: Vec<u8>) -> Result<(), Errno> {
                    Err(Errno::ENOSYS)
                }
            },
        ),
        (
            "set_exec_filter_install_answer",
            syn::parse_quote! {
                fn set_exec_filter_install_answer(
                    &mut self,
                    _answer: FilterInstallAnswer,
                ) -> Result<(), Errno> {
                    Err(Errno::ENOSYS)
                }
            },
        ),
    ] {
        if !pending
            .items
            .iter()
            .any(|item| matches!(item, TraitItem::Fn(m) if m.sig.ident == name))
        {
            pending.items.push(method);
        }
    }
    assert_eq!(
        forwarding_difference(&pending, &adapter),
        (BTreeSet::new(), BTreeSet::new())
    );
    assert_eq!(
        forwarding_difference(&pending, &incomplete),
        (BTreeSet::from([omitted.to_owned()]), BTreeSet::new()),
        "the window must not hide another omission"
    );
    for name in [
        "exec_handoff_supported",
        "set_exec_handoff",
        "set_exec_filter_install_answer",
    ] {
        let mut changed = pending.clone();
        for item in &mut changed.items {
            if let TraitItem::Fn(method) = item
                && method.sig.ident == name
            {
                method.default = Some(syn::parse_quote!({ todo!() }));
            }
        }
        assert_eq!(
            forwarding_difference(&changed, &adapter),
            (BTreeSet::from([name.to_owned()]), BTreeSet::new()),
            "the window must close when {name}'s default changes"
        );
    }
    for forwarder in [
        syn::parse_quote! {
            fn exec_handoff_supported(&self) -> Option<ExecHandoffSite> {
                self.inner.exec_handoff_supported()
            }
        },
        syn::parse_quote! {
            fn set_exec_handoff(&mut self, bytes: Vec<u8>) -> Result<(), Errno> {
                self.inner.set_exec_handoff(bytes)
            }
        },
        syn::parse_quote! {
            fn set_exec_filter_install_answer(
                &mut self,
                answer: FilterInstallAnswer,
            ) -> Result<(), Errno> {
                self.inner.set_exec_filter_install_answer(answer)
            }
        },
    ] {
        let mut forwarded = adapter.clone();
        forwarded.items.push(forwarder);
        let expired = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            forwarding_difference(&pending, &forwarded)
        }))
        .expect_err("the exception must fail once a forwarder exists");
        assert_eq!(
            expired.downcast_ref::<String>().map(String::as_str),
            Some("the exec handoff is forwarded now; delete its temporary exception")
        );
    }
}
