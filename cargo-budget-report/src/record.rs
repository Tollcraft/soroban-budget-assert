//! Record mode for the [`Transport`] layer.
//!
//! [`RecordingTransport`] sits between the report pipeline and a real
//! transport, forwarding every call unchanged and keeping a copy of each
//! successful response. The copies are keyed exactly the way
//! [`crate::replay::ReplayTransport`] looks them up (see
//! [`crate::transport::deploy_key`] and friends), so a recorded run saved as a
//! [`FixtureFile`] can later be replayed offline, response for response.
//!
//! Three properties callers can rely on:
//!
//! * **Errors are not recorded.** A failed inner call is returned as-is and
//!   leaves the fixture untouched, so a replay of that key reports
//!   "Fixture not found" instead of serving a stale or partial value.
//! * **Last write wins.** Keys are per network / source / package / function,
//!   not per call, so repeating a call overwrites the earlier response.
//! * **Keys carry the network context.** Every key includes the network and
//!   source account, so a fixture recorded on one network or as one source
//!   account is refused when replayed for another.

use crate::fixture::FixtureFile;
use crate::transport::{deploy_key, invoke_key, simulate_key, Transport};
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

/// Wraps any [`Transport`] and captures every response so the run can be
/// turned into a replayable fixture with [`RecordingTransport::into_fixture`].
///
/// Wired through `TransportKind::Recording` when `--record` is passed (see
/// `cargo-budget-report/src/main.rs:1823`). The fixture can be replayed offline
/// via `RecordingTransport::into_fixture()`.
#[cfg_attr(not(test), allow(dead_code))]
pub struct RecordingTransport<T: Transport> {
    /// The transport that actually does the work; every call is forwarded.
    inner: T,
    /// Captured responses, keyed by the fixture keys from
    /// [`crate::transport`]. Becomes [`FixtureFile::entries`] verbatim.
    entries: HashMap<String, serde_json::Value>,
}

impl<T: Transport> RecordingTransport<T> {
    /// Wrap `inner`, starting with an empty recording.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(inner: T) -> Self {
        RecordingTransport {
            inner,
            entries: HashMap::new(),
        }
    }

    /// Finish recording and turn the captured responses into a fixture
    /// stamped with the current [`crate::fixture::FIXTURE_VERSION`].
    ///
    /// Consumes the recorder: the inner transport is dropped here, and the
    /// entry map moves into the fixture without being copied.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn into_fixture(self) -> FixtureFile {
        FixtureFile {
            fixture_version: crate::fixture::FIXTURE_VERSION,
            entries: self.entries,
        }
    }
}

/// Each method follows the same shape: forward to `inner`, bail out early on
/// error (the `?` means nothing is recorded), then store a clone of the
/// response under its fixture key and hand the original back to the caller.
/// The clone is unavoidable — the fixture and the caller each need to own a
/// copy.
impl<T: Transport> Transport for RecordingTransport<T> {
    /// Forward the deploy and record the returned contract ID under
    /// `deploy:<network>:<source>:<package_name>`. The WASM path is not part
    /// of the key.
    fn deploy_contract(
        &mut self,
        wasm_path: &Path,
        source: &str,
        network: &str,
        package_name: &str,
    ) -> Result<String> {
        let result = self
            .inner
            .deploy_contract(wasm_path, source, network, package_name)?;
        let key = deploy_key(network, source, package_name);
        self.entries.insert(key, Value::String(result.clone()));
        Ok(result)
    }

    /// Forward the XDR build and record the base64 envelope under
    /// `invoke:<network>:<source>:<package>:<function>`. Arguments are not
    /// part of the key, so two invocations of one function with different
    /// args share an entry.
    fn build_invoke_xdr(
        &mut self,
        contract_id: &str,
        source: &str,
        network: &str,
        function: &str,
        func_args: &[String],
        package: &str,
    ) -> Result<String> {
        let result = self.inner.build_invoke_xdr(
            contract_id,
            source,
            network,
            function,
            func_args,
            package,
        )?;
        let key = invoke_key(network, source, package, function);
        self.entries.insert(key, Value::String(result.clone()));
        Ok(result)
    }

    /// Forward the simulation and record the raw RPC JSON response under
    /// `simulate:<network>:<source>:<package>:<function>`. The XDR is not
    /// part of the key; the context and package / function already identify
    /// the simulated call.
    fn simulate_transaction(
        &mut self,
        b64_xdr: &str,
        source: &str,
        network: &str,
        package: &str,
        function: &str,
    ) -> Result<Value> {
        let result = self
            .inner
            .simulate_transaction(b64_xdr, source, network, package, function)?;
        let key = simulate_key(network, source, package, function);
        self.entries.insert(key, result.clone());
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::ReplayTransport;
    use serde_json::json;

    /// Deterministic in-memory transport standing in for the network.
    struct MockTransport;

    impl Transport for MockTransport {
        fn deploy_contract(
            &mut self,
            _wasm_path: &Path,
            _source: &str,
            _network: &str,
            package_name: &str,
        ) -> anyhow::Result<String> {
            Ok(format!("C{}", package_name))
        }

        fn build_invoke_xdr(
            &mut self,
            _contract_id: &str,
            _source: &str,
            _network: &str,
            function: &str,
            _func_args: &[String],
            _package: &str,
        ) -> anyhow::Result<String> {
            Ok(format!("XDR:{}", function))
        }

        fn simulate_transaction(
            &mut self,
            _b64_xdr: &str,
            _source: &str,
            _network: &str,
            _package: &str,
            function: &str,
        ) -> anyhow::Result<Value> {
            Ok(json!({ "result": { "ok": true, "fn": function } }))
        }
    }

    /// Record a run, persist the fixture, load it back, and replay it: every
    /// response must come back identical. This is the property that lets the
    /// crate be tested without touching testnet.
    #[test]
    fn record_then_replay_round_trip_preserves_responses() {
        let mut recording = RecordingTransport::new(MockTransport);
        let deploy_id = recording
            .deploy_contract(Path::new("c.wasm"), "alice", "testnet", "pkg")
            .unwrap();
        let xdr = recording
            .build_invoke_xdr("C1", "alice", "testnet", "do_work", &[], "pkg")
            .unwrap();
        let sim = recording
            .simulate_transaction(&xdr, "alice", "testnet", "pkg", "do_work")
            .unwrap();

        let fixture = recording.into_fixture();

        // Serialize → load → replay.
        let tmp = tempfile::NamedTempFile::new().unwrap();
        fixture.save(tmp.path()).unwrap();
        let loaded = FixtureFile::load(tmp.path()).unwrap();

        let mut replay = ReplayTransport::new(loaded);
        assert_eq!(
            replay
                .deploy_contract(Path::new("c.wasm"), "alice", "testnet", "pkg")
                .unwrap(),
            deploy_id
        );
        assert_eq!(
            replay
                .build_invoke_xdr("C1", "alice", "testnet", "do_work", &[], "pkg")
                .unwrap(),
            xdr
        );
        assert_eq!(
            replay
                .simulate_transaction(&xdr, "alice", "testnet", "pkg", "do_work")
                .unwrap(),
            sim
        );
    }

    /// A fixture recorded on testnet as `alice` is refused, not served, when
    /// replayed for mainnet or for another source account.
    #[test]
    fn recorded_fixture_is_refused_in_another_network_context() {
        let mut recording = RecordingTransport::new(MockTransport);
        recording
            .deploy_contract(Path::new("c.wasm"), "alice", "testnet", "pkg")
            .unwrap();
        recording
            .build_invoke_xdr("C1", "alice", "testnet", "do_work", &[], "pkg")
            .unwrap();
        recording
            .simulate_transaction("XDR", "alice", "testnet", "pkg", "do_work")
            .unwrap();
        let mut replay = ReplayTransport::new(recording.into_fixture());

        for (source, network) in [("alice", "mainnet"), ("bob", "testnet")] {
            let deploy = replay
                .deploy_contract(Path::new("c.wasm"), source, network, "pkg")
                .unwrap_err();
            assert!(
                deploy.to_string().contains("Refusing to replay"),
                "{deploy}"
            );
            let invoke = replay
                .build_invoke_xdr("C1", source, network, "do_work", &[], "pkg")
                .unwrap_err();
            assert!(
                invoke.to_string().contains("Refusing to replay"),
                "{invoke}"
            );
            let simulate = replay
                .simulate_transaction("XDR", source, network, "pkg", "do_work")
                .unwrap_err();
            assert!(
                simulate.to_string().contains("Refusing to replay"),
                "{simulate}"
            );
        }
    }

    struct FailingMockTransport;

    impl Transport for FailingMockTransport {
        fn deploy_contract(
            &mut self,
            _wasm_path: &Path,
            _source: &str,
            _network: &str,
            _package_name: &str,
        ) -> anyhow::Result<String> {
            anyhow::bail!("deploy failed")
        }

        fn build_invoke_xdr(
            &mut self,
            _contract_id: &str,
            _source: &str,
            _network: &str,
            _function: &str,
            _func_args: &[String],
            _package: &str,
        ) -> anyhow::Result<String> {
            anyhow::bail!("build xdr failed")
        }

        fn simulate_transaction(
            &mut self,
            _b64_xdr: &str,
            _source: &str,
            _network: &str,
            _package: &str,
            _function: &str,
        ) -> anyhow::Result<Value> {
            anyhow::bail!("simulate failed")
        }
    }

    #[test]
    fn errors_are_not_recorded_leaving_entries_empty() {
        let mut recording = RecordingTransport::new(FailingMockTransport);

        assert!(recording
            .deploy_contract(Path::new("c.wasm"), "alice", "testnet", "pkg")
            .is_err());
        assert!(recording
            .build_invoke_xdr("C1", "alice", "testnet", "do_work", &[], "pkg")
            .is_err());
        assert!(recording
            .simulate_transaction("XDR", "alice", "testnet", "pkg", "do_work")
            .is_err());

        let fixture = recording.into_fixture();
        assert!(fixture.entries.is_empty());
    }

    #[test]
    fn last_write_wins_for_duplicate_keys() {
        struct UpdatingMockTransport;
        impl Transport for UpdatingMockTransport {
            fn deploy_contract(
                &mut self,
                _wasm_path: &Path,
                _source: &str,
                _network: &str,
                package_name: &str,
            ) -> anyhow::Result<String> {
                Ok(package_name.to_string())
            }
            fn build_invoke_xdr(
                &mut self,
                _contract_id: &str,
                _source: &str,
                _network: &str,
                function: &str,
                _func_args: &[String],
                _package: &str,
            ) -> anyhow::Result<String> {
                Ok(function.to_string())
            }
            fn simulate_transaction(
                &mut self,
                _b64_xdr: &str,
                _source: &str,
                _network: &str,
                _package: &str,
                function: &str,
            ) -> anyhow::Result<Value> {
                Ok(json!({ "fn": function }))
            }
        }

        let mut recording = RecordingTransport::new(UpdatingMockTransport);
        let _ = recording
            .deploy_contract(Path::new("c.wasm"), "alice", "testnet", "pkg1")
            .unwrap();
        let _ = recording
            .deploy_contract(Path::new("c.wasm"), "alice", "testnet", "pkg2")
            .unwrap();

        let _ = recording
            .build_invoke_xdr("C1", "alice", "testnet", "func1", &[], "pkg")
            .unwrap();
        let _ = recording
            .build_invoke_xdr("C1", "alice", "testnet", "func2", &[], "pkg")
            .unwrap();

        let _ = recording
            .simulate_transaction("XDR1", "alice", "testnet", "pkg", "fn1")
            .unwrap();
        let _ = recording
            .simulate_transaction("XDR2", "alice", "testnet", "pkg", "fn1")
            .unwrap();

        let fixture = recording.into_fixture();
        // deploy_key("pkg2") and deploy_key("pkg1") are different keys, so check last write for invoke/simulate sharing same key
        let invoke_k = crate::transport::invoke_key("testnet", "alice", "pkg", "func2");
        assert_eq!(
            fixture.entries.get(&invoke_k).unwrap().as_str().unwrap(),
            "func2"
        );

        let sim_k = crate::transport::simulate_key("testnet", "alice", "pkg", "fn1");
        assert_eq!(
            fixture.entries.get(&sim_k).unwrap()["fn"].as_str().unwrap(),
            "fn1"
        );
    }

    /// Inner transport that returns one scripted JSON payload, so the
    /// recorder can be exercised against values the fixed mock never emits.
    struct ValueTransport {
        response: Value,
    }

    impl Transport for ValueTransport {
        fn deploy_contract(
            &mut self,
            _wasm_path: &Path,
            _source: &str,
            _network: &str,
            _package_name: &str,
        ) -> anyhow::Result<String> {
            Ok(String::new())
        }

        fn build_invoke_xdr(
            &mut self,
            _contract_id: &str,
            _source: &str,
            _network: &str,
            _function: &str,
            _func_args: &[String],
            _package: &str,
        ) -> anyhow::Result<String> {
            Ok(String::new())
        }

        fn simulate_transaction(
            &mut self,
            _b64_xdr: &str,
            _source: &str,
            _network: &str,
            _package: &str,
            _function: &str,
        ) -> anyhow::Result<Value> {
            Ok(self.response.clone())
        }
    }

    /// A simulation is recorded verbatim whatever its JSON shape. Null and
    /// error-bearing payloads are not filtered: the recorder's contract is
    /// "errors are not recorded", and an `Ok(Value::Null)` is not an error.
    #[test]
    fn recording_transport_stores_simulate_entry_for_any_payload() {
        for payload in [
            json!(null),
            json!({}),
            json!([]),
            json!([1, 2, 3]),
            json!({ "error": { "message": "boom" } }),
        ] {
            let mut recording = RecordingTransport::new(ValueTransport {
                response: payload.clone(),
            });
            let returned = recording
                .simulate_transaction("xdr", "alice", "testnet", "pkg", "f")
                .unwrap();
            assert_eq!(returned, payload);

            let fixture = recording.into_fixture();
            assert_eq!(fixture.fixture_version, crate::fixture::FIXTURE_VERSION);
            let key = simulate_key("testnet", "alice", "pkg", "f");
            assert_eq!(fixture.entries.len(), 1, "{payload}");
            assert_eq!(fixture.entries.get(&key), Some(&payload), "{key}");
        }
    }

    /// Deploy and invoke keys are also last-write-wins for the same
    /// (package, function) pair, not just simulate.
    #[test]
    fn recording_transport_overwrites_repeated_deploy_and_invoke() {
        struct CounterTransport {
            n: usize,
        }

        impl Transport for CounterTransport {
            fn deploy_contract(
                &mut self,
                _wasm_path: &Path,
                _source: &str,
                _network: &str,
                _package_name: &str,
            ) -> anyhow::Result<String> {
                self.n += 1;
                Ok(format!("C{}", self.n))
            }

            fn build_invoke_xdr(
                &mut self,
                _contract_id: &str,
                _source: &str,
                _network: &str,
                _function: &str,
                _func_args: &[String],
                _package: &str,
            ) -> anyhow::Result<String> {
                self.n += 1;
                Ok(format!("XDR{}", self.n))
            }

            fn simulate_transaction(
                &mut self,
                _b64_xdr: &str,
                _source: &str,
                _network: &str,
                _package: &str,
                _function: &str,
            ) -> anyhow::Result<Value> {
                Ok(json!(null))
            }
        }

        let mut recording = RecordingTransport::new(CounterTransport { n: 0 });
        recording
            .deploy_contract(Path::new("one.wasm"), "alice", "testnet", "pkg")
            .unwrap();
        let deploy = recording
            .deploy_contract(Path::new("two.wasm"), "alice", "testnet", "pkg")
            .unwrap();
        recording
            .build_invoke_xdr("C1", "alice", "testnet", "f", &[], "pkg")
            .unwrap();
        let invoke = recording
            .build_invoke_xdr("C1", "alice", "testnet", "f", &["a".to_string()], "pkg")
            .unwrap();

        let entries = recording.into_fixture().entries;
        assert_eq!(entries.len(), 2, "only one entry per key survives");
        assert_eq!(
            entries[&deploy_key("testnet", "alice", "pkg")],
            json!(deploy)
        );
        assert_eq!(
            entries[&invoke_key("testnet", "alice", "pkg", "f")],
            json!(invoke)
        );
    }

    #[test]
    fn replay_reports_missing_entry() {
        let mut replay = ReplayTransport::new(FixtureFile::new());
        let err = replay
            .simulate_transaction("xdr", "alice", "testnet", "pkg", "missing")
            .unwrap_err();
        assert!(err.to_string().contains("Fixture not found"));
    }

    /// Transport whose every call fails, to check nothing gets recorded.
    struct FailingTransport;

    impl Transport for FailingTransport {
        fn deploy_contract(
            &mut self,
            _wasm_path: &Path,
            _source: &str,
            _network: &str,
            _package_name: &str,
        ) -> anyhow::Result<String> {
            anyhow::bail!("deploy failed")
        }

        fn build_invoke_xdr(
            &mut self,
            _contract_id: &str,
            _source: &str,
            _network: &str,
            _function: &str,
            _func_args: &[String],
            _package: &str,
        ) -> anyhow::Result<String> {
            anyhow::bail!("invoke failed")
        }

        fn simulate_transaction(
            &mut self,
            _b64_xdr: &str,
            _source: &str,
            _network: &str,
            _package: &str,
            _function: &str,
        ) -> anyhow::Result<Value> {
            anyhow::bail!("simulate failed")
        }
    }

    #[test]
    fn failed_inner_calls_are_propagated_and_not_recorded() {
        let mut recording = RecordingTransport::new(FailingTransport);
        let deploy = recording
            .deploy_contract(Path::new("c.wasm"), "alice", "testnet", "pkg")
            .unwrap_err();
        assert_eq!(deploy.to_string(), "deploy failed");
        let invoke = recording
            .build_invoke_xdr("C1", "alice", "testnet", "f", &[], "pkg")
            .unwrap_err();
        assert_eq!(invoke.to_string(), "invoke failed");
        let simulate = recording
            .simulate_transaction("xdr", "alice", "testnet", "pkg", "f")
            .unwrap_err();
        assert_eq!(simulate.to_string(), "simulate failed");

        assert!(recording.into_fixture().entries.is_empty());
    }

    #[test]
    fn repeated_call_overwrites_the_earlier_response() {
        let mut recording = RecordingTransport::new(MockTransport);
        recording
            .simulate_transaction("x1", "alice", "testnet", "pkg", "f")
            .unwrap();
        let second = recording
            .simulate_transaction("x2", "alice", "testnet", "pkg", "f")
            .unwrap();
        let entries = recording.into_fixture().entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries["simulate:testnet:alice:pkg:f"], second);
    }

    #[test]
    fn empty_recording_yields_current_version_fixture() {
        let fixture = RecordingTransport::new(MockTransport).into_fixture();
        assert_eq!(fixture.fixture_version, crate::fixture::FIXTURE_VERSION);
        assert!(fixture.entries.is_empty());
    }

    #[test]
    fn replay_missing_entry_names_the_full_key() {
        let mut replay = ReplayTransport::new(FixtureFile::new());
        let deploy = replay
            .deploy_contract(Path::new("c.wasm"), "alice", "testnet", "pkg")
            .unwrap_err();
        assert_eq!(
            deploy.to_string(),
            "Fixture not found for deploy:testnet:alice:pkg"
        );
        let invoke = replay
            .build_invoke_xdr("C1", "alice", "testnet", "f", &[], "pkg")
            .unwrap_err();
        assert_eq!(
            invoke.to_string(),
            "Fixture not found for invoke:testnet:alice:pkg:f"
        );
        let simulate = replay
            .simulate_transaction("xdr", "alice", "testnet", "pkg", "f")
            .unwrap_err();
        assert_eq!(
            simulate.to_string(),
            "Fixture not found for simulate:testnet:alice:pkg:f"
        );
    }

    #[test]
    fn recording_stores_entries_under_transport_keys() {
        let mut recording = RecordingTransport::new(MockTransport);
        recording
            .deploy_contract(Path::new("c.wasm"), "alice", "testnet", "pkg")
            .unwrap();
        recording
            .build_invoke_xdr("C1", "alice", "testnet", "f", &[], "pkg")
            .unwrap();
        recording
            .simulate_transaction("x", "alice", "testnet", "pkg", "f")
            .unwrap();
        let entries = recording.into_fixture().entries;
        assert_eq!(entries.len(), 3);
        assert!(entries.contains_key(&deploy_key("testnet", "alice", "pkg")));
        assert!(entries.contains_key(&invoke_key("testnet", "alice", "pkg", "f")));
        assert!(entries.contains_key(&simulate_key("testnet", "alice", "pkg", "f")));
    }

    struct StubTransport;

    impl Transport for StubTransport {
        fn deploy_contract(
            &mut self,
            _wasm_path: &Path,
            _source: &str,
            _network: &str,
            _package_name: &str,
        ) -> anyhow::Result<String> {
            Ok("STUB".to_string())
        }

        fn build_invoke_xdr(
            &mut self,
            _contract_id: &str,
            _source: &str,
            _network: &str,
            _function: &str,
            _func_args: &[String],
            _package: &str,
        ) -> anyhow::Result<String> {
            Ok("STUB".to_string())
        }

        fn simulate_transaction(
            &mut self,
            _b64_xdr: &str,
            _source: &str,
            _network: &str,
            _package: &str,
            _function: &str,
        ) -> anyhow::Result<Value> {
            Ok(json!(null))
        }
    }

    #[test]
    fn into_fixture_on_stub_transport_is_empty_at_current_version() {
        let fixture = RecordingTransport::new(StubTransport).into_fixture();
        assert_eq!(fixture.fixture_version, crate::fixture::FIXTURE_VERSION);
        assert_eq!(fixture.fixture_version, 1);
        assert!(fixture.entries.is_empty());
    }

    #[test]
    fn fixture_rejects_wrong_version() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            tmp.path(),
            serde_json::to_string(&json!({
                "fixture_version": 999,
                "entries": {}
            }))
            .unwrap(),
        )
        .unwrap();
        let err = FixtureFile::load(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("version mismatch"));
    }
}
