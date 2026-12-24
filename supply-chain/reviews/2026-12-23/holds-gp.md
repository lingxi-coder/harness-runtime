# Exclusions

* outref 0.5.2 was already held for its unsafe constructor contract in 2026-11-03/batch002-lane-a-continuation.md.
* markup5ever_rcdom 0.3.0 describes itself in README.md as a test implementation without production support for malicious or nontrivial inputs. Its public mutable children and weak-parent graph rely on strict invariants, with assertions and RefCell borrowing in Drop. No production assurance.
* opentelemetry-prometheus 0.31.0 still ships README.md with a discontinuation and dependency security warning referencing 0.29. This may be stale. The README alone does not establish a current vulnerability. Defer until reconciled.
* No generated assets, cryptographic or platform FFI packages included.
