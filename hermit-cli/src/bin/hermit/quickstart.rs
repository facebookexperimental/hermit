/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! `hermit quickstart`: short guides for applying Hermit, printed by the
//! binary itself so a reader needs no checkout to get started.
//!
//! Each topic is one Markdown file under `quickstart/`, embedded here with
//! `include_str!`. That file is the only copy, so the guide a reader finds in
//! the tree and the guide the binary prints can't drift apart. [`TOPICS`] is
//! likewise the only list: the listing, `--all` and the tests all read it,
//! which is what keeps a new topic from shipping unlisted.
//!
//! The guides say what works today and name their limits in place. A topic
//! that isn't true yet doesn't get a row, because a listing is a promise.

use std::io::Write;

use clap::Parser;
use hermit::Error;
use hermit::ExitStatus;

/// One guide, with the state the listing prints for it.
struct Topic {
    /// The flag that prints this topic, without the leading dashes.
    flag: &'static str,
    /// How far the topic can be trusted today, in a word or two.
    state: &'static str,
    /// One line for the listing.
    summary: &'static str,
    /// The guide itself.
    text: &'static str,
}

const TOPICS: &[Topic] = &[
    Topic {
        flag: "run",
        state: "ready",
        summary: "Run a program deterministically, and check that two runs match.",
        text: include_str!("quickstart/run.md"),
    },
    Topic {
        flag: "crash",
        state: "ready, record/replay experimental",
        summary: "Turn a crash report into one command that fails every time.",
        text: include_str!("quickstart/crash.md"),
    },
    Topic {
        flag: "qemu",
        state: "ready for one emulated CPU",
        summary: "Boot Linux in QEMU's software emulator under Hermit.",
        text: include_str!("quickstart/qemu.md"),
    },
    Topic {
        flag: "chaos",
        state: "ready",
        summary: "Explore thread schedules by seed to find concurrency bugs.",
        text: include_str!("quickstart/chaos.md"),
    },
    Topic {
        flag: "analyze",
        state: "ready for userspace",
        summary: "Bisect passing and failing schedules down to the racing events.",
        text: include_str!("quickstart/analyze.md"),
    },
    Topic {
        flag: "reproduce",
        state: "partial",
        summary: "Rerun an audited image run and check its output. Image-only, empty stdin.",
        text: include_str!("quickstart/reproduce.md"),
    },
    Topic {
        flag: "reprobuild",
        state: "partial",
        summary: "Build twice under a pinned clock and compare. Hermit doesn't fetch inputs yet.",
        text: include_str!("quickstart/reprobuild.md"),
    },
];

/// Print short guides for applying Hermit.
///
/// With no topic, this prints the topics and how far each can be trusted
/// today. One flag prints that guide, and `--all` prints every guide, which
/// is the form an agent wants when it would rather read the lot in one go.
/// The guides are short by design; `docs/USER_GUIDE.md` stays the reference,
/// and the demos stay the evidence underneath them.
#[derive(Debug, Parser)]
#[clap(group(clap::ArgGroup::new("topic").args([
    "run", "crash", "qemu", "chaos", "analyze", "reproduce", "reprobuild", "all",
])))]
pub struct QuickstartOpts {
    /// Run a program deterministically, and check that two runs match.
    #[clap(long)]
    run: bool,

    /// Turn a crash report into one command that fails every time.
    #[clap(long)]
    crash: bool,

    /// Boot Linux in QEMU's software emulator under Hermit.
    #[clap(long)]
    qemu: bool,

    /// Explore thread schedules by seed to find concurrency bugs.
    #[clap(long)]
    chaos: bool,

    /// Bisect passing and failing schedules down to the racing events.
    #[clap(long)]
    analyze: bool,

    /// Rerun an audited image run and check its output (partial).
    #[clap(long)]
    reproduce: bool,

    /// Build twice under a pinned clock and compare (partial).
    #[clap(long)]
    reprobuild: bool,

    /// Print every guide, in listing order.
    #[clap(long)]
    all: bool,
}

impl QuickstartOpts {
    pub fn main(&self) -> Result<ExitStatus, Error> {
        let mut stdout = std::io::stdout().lock();
        write!(stdout, "{}", self.render())?;
        Ok(ExitStatus::Exited(0))
    }

    /// What this invocation prints. Separate from [`Self::main`] so the tests
    /// can read it without capturing the process's stdout.
    fn render(&self) -> String {
        if self.all {
            return TOPICS
                .iter()
                .map(|topic| topic.text)
                .collect::<Vec<_>>()
                .join("\n---\n\n");
        }
        match self.selected() {
            Some(topic) => topic.text.to_owned(),
            None => listing(),
        }
    }

    /// The topic the flags name. Clap's group admits at most one, so this
    /// doesn't have to decide what two would mean.
    fn selected(&self) -> Option<&'static Topic> {
        let flag = if self.run {
            "run"
        } else if self.crash {
            "crash"
        } else if self.qemu {
            "qemu"
        } else if self.chaos {
            "chaos"
        } else if self.analyze {
            "analyze"
        } else if self.reproduce {
            "reproduce"
        } else if self.reprobuild {
            "reprobuild"
        } else {
            return None;
        };
        TOPICS.iter().find(|topic| topic.flag == flag)
    }
}

/// The bare `hermit quickstart` output: every topic, its state, and how to
/// read one.
fn listing() -> String {
    let mut out = String::from(
        "# Hermit quickstart\n\n\
         Short guides for applying Hermit, each one honest about where it stops.\n\
         Print one with `hermit quickstart --<topic>`, or all of them with `--all`.\n\n",
    );
    for topic in TOPICS {
        out.push_str(&format!(
            "- `--{}` ({}) — {}\n",
            topic.flag, topic.state, topic.summary
        ));
    }
    out.push_str(
        "\nTopics that aren't true today aren't listed. Hermit doesn't fetch or pin a\n\
         build's inputs, audited runs don't take input files or a real stdin yet, chaos\n\
         varies schedules rather than inputs, and localizing a race in a whole operating\n\
         system is unproven. The guides above say so where it matters.\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::QuickstartOpts;
    use super::TOPICS;
    use super::listing;

    fn render(args: &[&str]) -> String {
        let mut argv = vec!["quickstart"];
        argv.extend_from_slice(args);
        QuickstartOpts::try_parse_from(argv).unwrap().render()
    }

    /// Every flag in the table parses, and prints that topic's own guide
    /// rather than another one or the listing.
    #[test]
    fn every_topic_prints_its_own_guide() {
        for topic in TOPICS {
            let printed = render(&[&format!("--{}", topic.flag)]);
            assert_eq!(
                printed, topic.text,
                "--{} printed the wrong text",
                topic.flag
            );
            assert!(
                printed.starts_with("# "),
                "--{} doesn't lead with its title",
                topic.flag
            );
            assert!(
                printed.len() > 1000,
                "--{} is too short to be a guide ({} bytes)",
                topic.flag,
                printed.len()
            );
            assert!(
                printed.ends_with('\n'),
                "--{} has no final newline",
                topic.flag
            );
        }
    }

    /// The listing names every topic once, with its state, and names no topic
    /// the table doesn't hold.
    #[test]
    fn the_listing_is_complete_and_nothing_more() {
        let listed = listing();
        assert_eq!(render(&[]), listed, "a bare quickstart prints the listing");
        let rows: Vec<&str> = listed
            .lines()
            .filter(|line| line.starts_with("- `"))
            .collect();
        assert_eq!(
            rows.len(),
            TOPICS.len(),
            "the listing has {} rows for {} topics:\n{listed}",
            rows.len(),
            TOPICS.len()
        );
        for topic in TOPICS {
            let row = format!("- `--{}` ({}) — {}", topic.flag, topic.state, topic.summary);
            assert!(
                rows.contains(&row.as_str()),
                "missing row {row:?} in:\n{listed}"
            );
        }
        // Partial topics have to say so where a reader chooses between them,
        // not only three paragraphs into the guide.
        for flag in ["reproduce", "reprobuild"] {
            assert!(
                listed.contains(&format!("`--{flag}` (partial)")),
                "--{flag} isn't marked partial in the listing:\n{listed}"
            );
        }
    }

    #[test]
    fn all_prints_every_guide_once() {
        let all = render(&["--all"]);
        for topic in TOPICS {
            assert_eq!(
                all.matches(topic.text).count(),
                1,
                "--all should hold --{} exactly once",
                topic.flag
            );
        }
    }

    #[test]
    fn an_unknown_topic_or_two_topics_are_refused_by_name() {
        let unknown = QuickstartOpts::try_parse_from(["quickstart", "--fuzzing"])
            .expect_err("an unknown topic must not fall back to the listing");
        assert!(
            unknown.to_string().contains("--fuzzing"),
            "the refusal should name the topic that doesn't exist: {unknown}"
        );
        assert!(
            QuickstartOpts::try_parse_from(["quickstart", "--run", "--chaos"]).is_err(),
            "two topics have no meaning; --all is the way to read several"
        );
        assert!(QuickstartOpts::try_parse_from(["quickstart", "--all", "--run"]).is_err());
    }

    /// The guides ship in the open-source binary, so they can't carry a host,
    /// path, team or wrapper that only exists in one place. This catches the
    /// names that have leaked into guides before; it isn't a proof of good
    /// taste, and a reviewer still reads the prose.
    ///
    /// Each forbidden name appears only as its byte length and SHA-256, so
    /// the public source that guards against internal names doesn't carry
    /// them itself. The check hashes every window of the right length in the
    /// lowercased text, which finds exactly the substrings a plaintext list
    /// would, including names holding a space or a hyphen. To add a name,
    /// add its length and the SHA-256 of its lowercase spelling.
    #[test]
    fn no_guide_carries_an_internal_name() {
        const FORBIDDEN: [(usize, &str); 15] = [
            (
                8,
                "f4a38066f8256fbbe5ae32023d6d530b8d8da85bc3adea27b46a253b3b9e8fbe",
            ),
            (
                6,
                "745cf64d049777ec4ed20a16c7e70cdfb4e8bc3946b0aaa77e68ab99a51c836d",
            ),
            (
                10,
                "692c61b7c4280bec607f7f3218642979ff5f2eb2f382a4e4141297df5057d8f0",
            ),
            (
                6,
                "dd0533d0a46bfbfcb7d7a6d1beb35185958d20af741c438dd3c8236f46624403",
            ),
            (
                10,
                "ed53c48e02785b19f77acea1cb3b5b20a39fb2a261e03747be43c8f8e14844b8",
            ),
            (
                8,
                "2ef597ae555dd6b256bc0c9efc553012ceadc22f21f65517454e93ea7dcb58f3",
            ),
            (
                10,
                "9ac373df02fae15180128c64ca82cb998046cd732c922973d173f19ca0f1ff24",
            ),
            (
                13,
                "b3f3364068f16a1b1d4894e74242760639cbd07587a6454ebdcdb3c9518273e4",
            ),
            (
                8,
                "4dd5b6e2bf3bfd4f6a273018b06a65680ef9631f8e0156e6ddd6a06ca0510172",
            ),
            (
                6,
                "dda820158d142a0b73380cd3efa9ff7d9fa11336e9ba4b3693098964537d61a3",
            ),
            (
                11,
                "da381c8ed8e3b59bb19e2244394ae886f98013076128dc9e167118078a1f76dc",
            ),
            (
                7,
                "3ac11e3d4bd9058145ab781015a24e9ece3ba454587e8fd61f45ef51e135885a",
            ),
            (
                12,
                "e46abe9b03f3039c0d1c8bfba8879da4bd16cbf43de43ecc1d5ef29401e525d1",
            ),
            (
                10,
                "6605f930fd116a9ef43bbce5abc2ff39eb3111b61fa5a6ada804db7f3d19386e",
            ),
            (
                5,
                "39d687d63bf045aa6a7c843edf066a96f5dc261bf3781e0ad3ea41d3380ab75a",
            ),
        ];
        let search = |text: &str, table: &[(usize, &str)]| -> Option<(usize, usize)> {
            let lower = text.to_ascii_lowercase();
            let bytes = lower.as_bytes();
            table.iter().find_map(|(len, digest)| {
                bytes
                    .windows(*len)
                    .position(|window| detcore::Digest::new(window).to_string() == *digest)
                    .map(|at| (at, *len))
            })
        };
        let find = |text: &str| search(text, &FORBIDDEN);
        // The window search itself, with a public control word: it finds a
        // hit at its offset, in any case, and finds nothing in clean text.
        let control = [(
            6,
            "3348f46a82490e50a3eb660adc96894757ea48f9463b4abaa9e493534569ed9c",
        )];
        assert_eq!(search("a Hermit run", &control), Some((2, 6)));
        assert_eq!(find("hermit run --strict, plain public words"), None);
        for topic in TOPICS {
            assert_eq!(
                find(topic.text),
                None,
                "--{} names something a reader outside one workplace can't use (byte offset and length above)",
                topic.flag
            );
        }
        assert_eq!(find(&listing()), None, "the listing names an internal name");
    }
}
