# Offline engine lifecycle audit (refs #1034)

Run `cargo run -p nv-rs-core --example engine_lifecycle_audit --locked` and `cargo test -p nv-rs-core --example engine_lifecycle_audit --locked`.

The host-only audit calls the existing EngineSet planner rather than introducing a second dispatch mechanism. It checks unique and equal instance membership across init/load/unload/destroy, explicit provider-before-consumer ordering during init/load, reverse ordering on teardown, and rejects missing/omitted dependency endpoints. Cyclic or self dependencies cannot satisfy strict precedence.

The baseline uses the actual generated GV100 order and instance table with simulated successful construction; the extension adds one synthetic class and one explicitly declared dependency to the same planner and checks that every existing list retains its original order. The example does not discover real dependencies or register a live engine; no MMIO, kernel ABI, firmware or production behavior changes. Equal list sizes alone are insufficient evidence of a valid lifecycle plan.

This is an offline qualification step for future component manifests, not a physical GPU test or a claim of new engine support. Future work must source actual dependency edges and component contracts from verified hardware/firmware behavior.
