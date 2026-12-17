//! Native fixture for a local client with otherwise unused standard input.
//! Only the synthetic client promises to keep that descriptor open.

use super::root::ResolvedRoot;
use std::process::{Command, Stdio};

fn spawn_client(root: &ResolvedRoot, command: Command) -> std::io::Result<async_process::Child> {
    async_process::Command::from(command)
        .stdin(Stdio::from(root.fixture_lease()?))
        .spawn()
}

mod tests;

// Transfer fixtures stay limited to hosts with native ownership evidence.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod transfer {
    use super::ResolvedRoot;
    use sha2::{Digest, Sha256};

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Context {
        serial: String,
        transport: u64,
        volume: String,
        profile: String,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Fingerprint {
        size: u64,
        sha256: [u8; 32],
    }
    impl Fingerprint {
        fn of(bytes: &[u8]) -> Self {
            Self {
                size: bytes.len() as u64,
                sha256: Sha256::digest(bytes).into(),
            }
        }
    }

    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    enum Stop {
        Cancelled,
        ContextLost,
        OwnershipUnknown,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum ResultKind {
        Verified,
        AlreadyMatching,
        Failed,
        Unverified,
        NotAttempted,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Outcome {
        result: ResultKind,
        dispatched: bool,
    }

    #[derive(Debug, Clone, Copy)]
    enum Observation {
        Absent,
        Regular(Fingerprint),
        Unsafe,
    }

    #[derive(Debug, Clone, Copy)]
    enum Push {
        Completed,
        Failed,
        Interrupted(Stop),
    }

    // Fixture input is already scoped to a single reviewed internal directory.
    // Each operation addresses one leaf. No filesystem or command adapter exists.
    trait Fixture {
        fn check(&self, expected: &Context) -> Result<(), Stop>;
        fn source(&self, leaf: &str) -> Option<Fingerprint>;
        fn inspect(&self, leaf: &str) -> Observation;
        fn push(&mut self, serial: &str, leaf: &str) -> Push;
    }

    struct Leaf {
        name: String,
        source: Fingerprint,
        replacement: bool,
    }

    struct Review {
        context: Context,
        leaves: Vec<Leaf>,
    }

    struct Report {
        files: Vec<(String, Outcome)>,
        stopped: Option<Stop>,
    }

    impl Review {
        fn prepare(device: &impl Fixture, context: Context, names: &[&str]) -> Option<Self> {
            device.check(&context).ok()?;
            let mut names = names.to_vec();
            names.sort_unstable();
            let mut seen = std::collections::HashSet::new();
            let mut leaves = Vec::new();
            for name in names {
                if matches!(name, "" | "." | "..")
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b))
                    || !seen.insert(name.to_ascii_lowercase())
                {
                    return None;
                }
                let replacement = match device.inspect(name) {
                    Observation::Absent => false,
                    Observation::Regular(_) => true,
                    Observation::Unsafe => return None,
                };
                leaves.push(Leaf {
                    name: name.into(),
                    source: device.source(name)?,
                    replacement,
                });
            }
            Some(Self { context, leaves })
        }

        // Consuming the retained review prevents a second dispatch with the same consent.
        fn execute(
            self,
            _lease: &ResolvedRoot,
            device: &mut impl Fixture,
            consent: bool,
        ) -> Report {
            let mut stopped = (!consent).then_some(Stop::Cancelled);
            let mut files = Vec::new();
            for leaf in self.leaves {
                let mut dispatched = false;
                let result = if stopped.is_some() {
                    ResultKind::NotAttempted
                } else {
                    match leaf.transfer(&self.context, device, &mut dispatched) {
                        Ok(result) => result,
                        Err(reason) => {
                            stopped = Some(reason);
                            if dispatched {
                                ResultKind::Unverified
                            } else {
                                ResultKind::NotAttempted
                            }
                        }
                    }
                };
                files.push((leaf.name, Outcome { result, dispatched }));
            }
            Report { files, stopped }
        }
    }

    impl Leaf {
        fn transfer(
            &self,
            ctx: &Context,
            device: &mut impl Fixture,
            dispatched: &mut bool,
        ) -> Result<ResultKind, Stop> {
            use ResultKind::*;
            // Compare once for planning the push and again at dispatch. A file
            // that became identical between observations needs no write.
            for _ in 0..2 {
                device.check(ctx)?;
                if device.source(&self.name) != Some(self.source) {
                    return Ok(Failed);
                }
                let observed = device.inspect(&self.name);
                device.check(ctx)?;
                if device.source(&self.name) != Some(self.source) {
                    return Ok(Failed);
                }
                match (self.replacement, observed) {
                    (true, Observation::Regular(actual)) if actual == self.source => {
                        return Ok(AlreadyMatching)
                    }
                    (true, Observation::Regular(_)) | (false, Observation::Absent) => {}
                    _ => return Ok(Failed),
                }
            }
            *dispatched = true;
            match device.push(&ctx.serial, &self.name) {
                Push::Failed => return Ok(Failed),
                Push::Interrupted(reason) => return Err(reason),
                Push::Completed => {}
            }
            device.check(ctx)?;
            let readback = device.inspect(&self.name);
            device.check(ctx)?;
            Ok(match readback {
                Observation::Regular(actual) if actual == self.source => Verified,
                Observation::Unsafe => Unverified,
                _ => Failed,
            })
        }
    }

    use std::collections::BTreeMap;
    use ResultKind::*;

    struct Mock {
        context: Context,
        sources: BTreeMap<String, Fingerprint>,
        destinations: BTreeMap<String, Observation>,
        pushes: Vec<String>,
        fail: Option<Push>,
        readback: Option<Observation>,
        stop: Option<Stop>,
        inspections: std::cell::Cell<usize>,
        source_changes_at: Option<usize>,
        context_changes_at: Option<usize>,
        observations: std::cell::RefCell<std::collections::VecDeque<Observation>>,
    }
    impl Mock {
        fn new() -> Self {
            Self {
                context: Context {
                    serial: "fixture".into(),
                    transport: 7,
                    volume: "internal".into(),
                    profile: "selected".into(),
                },
                sources: ["a", "b", "c"]
                    .into_iter()
                    .map(|n| (n.into(), Fingerprint::of(n.as_bytes())))
                    .collect(),
                destinations: BTreeMap::new(),
                pushes: Vec::new(),
                fail: None,
                readback: None,
                stop: None,
                inspections: Default::default(),
                source_changes_at: None,
                context_changes_at: None,
                observations: Default::default(),
            }
        }
        fn review(&self) -> Review {
            Review::prepare(self, self.context.clone(), &["c", "b", "a"]).unwrap()
        }
    }
    impl Fixture for Mock {
        fn check(&self, expected: &Context) -> Result<(), Stop> {
            if let Some(reason) = self.stop {
                return Err(reason);
            }
            if expected != &self.context || self.context_changes_at == Some(self.inspections.get())
            {
                return Err(Stop::ContextLost);
            }
            Ok(())
        }
        fn source(&self, name: &str) -> Option<Fingerprint> {
            if self.source_changes_at == Some(self.inspections.get()) {
                return Some(Fingerprint::of(b"changed"));
            }
            self.sources.get(name).copied()
        }
        fn inspect(&self, name: &str) -> Observation {
            self.inspections.set(self.inspections.get() + 1);
            if let Some(value) = self.observations.borrow_mut().pop_front() {
                return value;
            }
            self.destinations
                .get(name)
                .copied()
                .unwrap_or(Observation::Absent)
        }
        fn push(&mut self, serial: &str, name: &str) -> Push {
            assert_eq!(serial, "fixture");
            self.pushes.push(name.into());
            if let Some(result) = self.fail.take() {
                return result;
            }
            self.destinations.insert(
                name.into(),
                self.readback
                    .take()
                    .unwrap_or(Observation::Regular(self.sources[name])),
            );
            Push::Completed
        }
    }

    fn run(review: Review, device: &mut Mock, consent: bool) -> Report {
        let temp = tempfile::tempdir().unwrap();
        let root = ResolvedRoot::for_test(temp.path().into(), false);
        review.execute(&root, device, consent)
    }

    #[test]
    fn exact_replacement_add_and_skip_preserve_unreviewed_leaf() {
        let mut m = Mock::new();
        m.destinations
            .insert("a".into(), Observation::Regular(Fingerprint::of(b"x")));
        m.destinations
            .insert("b".into(), Observation::Regular(m.sources["b"]));
        let sentinel = Fingerprint::of(b"untouched");
        m.destinations
            .insert("other".into(), Observation::Regular(sentinel));
        let r = run(m.review(), &mut m, true);
        assert_eq!(m.pushes, ["a", "c"]);
        assert!(matches!(m.inspect("other"),Observation::Regular(v) if v==sentinel));
        assert_eq!(r.files[0].1.result, Verified);
        assert_eq!(r.files[1].1.result, AlreadyMatching);
        assert!(!r.files[1].1.dispatched);
        assert_eq!(r.files[2].1.result, Verified);
        assert_eq!(r.stopped, None);
    }

    #[test]
    fn drift_and_unreviewed_paths_do_not_dispatch() {
        let mut m = Mock::new();
        for names in [&["a", "A"], &["a", "../x"], &["a", "b/c"]] {
            assert!(Review::prepare(&m, m.context.clone(), names).is_none());
        }
        m.destinations
            .insert("a".into(), Observation::Regular(m.sources["a"]));
        let review = m.review();
        m.sources.insert("a".into(), Fingerprint::of(b"y"));
        m.destinations
            .insert("b".into(), Observation::Regular(m.sources["b"]));
        m.destinations.insert("c".into(), Observation::Unsafe);
        assert!(run(review, &mut m, true)
            .files
            .iter()
            .all(|(_, o)| o.result == Failed && !o.dispatched));
        assert!(m.pushes.is_empty());
    }

    #[test]
    fn local_failures_continue_but_interrupted_push_stops() {
        let mut m = Mock::new();
        m.fail = Some(Push::Failed);
        m.readback = Some(Observation::Unsafe);
        let report = run(m.review(), &mut m, true);
        assert_eq!(report.files[0].1.result, Failed);
        assert_eq!(report.files[1].1.result, Unverified);
        assert_eq!(report.files[2].1.result, Verified);
        assert!(report.files.iter().all(|(_, o)| o.dispatched));
        let mut m = Mock::new();
        m.readback = Some(Observation::Regular(Fingerprint::of(b"x")));
        assert_eq!(run(m.review(), &mut m, true).files[0].1.result, Failed);
        for reason in [Stop::Cancelled, Stop::OwnershipUnknown, Stop::ContextLost] {
            let mut m = Mock::new();
            m.fail = Some(Push::Interrupted(reason));
            let r = run(m.review(), &mut m, true);
            assert_eq!(r.stopped, Some(reason));
            assert_eq!(r.files[0].1.result, Unverified);
            assert_eq!(r.files[1].1.result, NotAttempted);
            assert_eq!(m.pushes, ["a"]);
        }
    }

    #[test]
    fn refused_consent_remapping_and_uncertain_ownership_block_dispatch() {
        let mut m = Mock::new();
        assert_eq!(
            run(m.review(), &mut m, false).stopped,
            Some(Stop::Cancelled)
        );
        let review = m.review();
        m.context.transport += 1;
        assert_eq!(run(review, &mut m, true).stopped, Some(Stop::ContextLost));
        let review = m.review();
        m.stop = Some(Stop::OwnershipUnknown);
        assert_eq!(
            run(review, &mut m, true).stopped,
            Some(Stop::OwnershipUnknown)
        );
        assert!(m.pushes.is_empty());
    }

    #[test]
    fn final_recheck_skips_newly_matching_destination() {
        let mut m = Mock::new();
        let prior = Observation::Regular(Fingerprint::of(b"x"));
        m.observations
            .get_mut()
            .extend([prior, prior, Observation::Regular(m.sources["a"])]);
        let review = Review::prepare(&m, m.context.clone(), &["a"]).unwrap();
        let report = run(review, &mut m, true);
        assert_eq!(report.files[0].1.result, AlreadyMatching);
        assert!(!report.files[0].1.dispatched);
        assert!(m.pushes.is_empty());
        assert!(m.observations.borrow().is_empty());
    }

    #[test]
    fn source_drift_during_final_inspection_blocks_push() {
        let mut m = Mock::new();
        let review = Review::prepare(&m, m.context.clone(), &["a"]).unwrap();
        m.source_changes_at = Some(m.inspections.get() + 2);
        let report = run(review, &mut m, true);
        assert_eq!(report.files[0].1.result, Failed);
        assert!(m.pushes.is_empty());
    }

    #[test]
    fn context_drift_during_readback_stops_remaining_work() {
        let mut m = Mock::new();
        let review = m.review();
        m.context_changes_at = Some(m.inspections.get() + 3);
        let report = run(review, &mut m, true);
        assert_eq!(report.stopped, Some(Stop::ContextLost));
        assert_eq!(report.files[0].1.result, Unverified);
        assert_eq!(report.files[1].1.result, NotAttempted);
        assert_eq!(m.pushes, ["a"]);
    }
}
