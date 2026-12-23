# Registry source review, 2026-12-22

Codex (AI) performed this single review. No second reviewer. For each of the four versions below I verified the SHA-256 of the crates.io archive against both project locks, compared the entire regular-file set and contents to the registry source used for testing (excluding Cargo's .cargo-ok), and inspected both manifests and the Rust implementation. None has a build script, procedural macro, native object, unsafe Rust block or independent access to the network, files, processes or environment in its library. My conclusion for each is safe-to-deploy with the API assumptions below. Toolchain, dependencies, application call sites and example or benchmark deployment are outside this conclusion.

I compiled the libraries directly with rustc 1.98.1 on macOS ARM64 and ran downstream assertions in debug mode, plus the indicated upstream tests. No doctests, cross-target execution or whole-application tests are claimed.

## time-core 0.1.9

Archive SHA-256 `9e1c906769ad99c88eaa54e728060edef082f8e358ff32030cb7c7d315e81109`.

I read src/lib.rs, hint.rs, unit.rs and util.rs. This dependency-free no_std package exports time units and Gregorian calendar math. The cold path helper is empty and the branch hints preserve the input boolean. Macro expansions define zero-sized unit markers, tag ordering and sealed trait implementations for constant conversions. Ordering is by unit type, not numeric duration across types. The per and per_t functions select declared ratios, not caller-controlled divisors. Floating outputs may round. I checked all 36 default and explicit u64 conversions against products of 1000, 1000, 1000, 60, 60, 24 and 7 in order from nanoseconds to weeks.

The bounded leap-year implementation uses a wrapping product and mask. The general one uses wider arithmetic. Consumers must honor the range_validated year precondition and the month range 1 to 12, which debug assertions alone do not enforce in optimized binaries. February selects the leap result and the other months use the bit pattern of their index. ISO week counts match explicit signed residues modulo 400. With large-dates both off and on I checked every year from -9999 through 9999 plus i32 extremes against independent divisibility rules, month lengths, annual totals and ISO week counts derived from Jan 1 weekday using i64 Euclidean division. The bounded helper was tested at the extremes only with large-dates enabled.

## tower-layer 0.3.3

Archive SHA-256 `121c2a6cda46980bb0fcd1647ffaf6cd3fc79a013de288782836f6df9c48780e`.

I read src/lib.rs, identity.rs, layer_fn.rs, stack.rs and tuple.rs. No runtime dependencies. The Layer implementation for a shared reference delegates through the borrowed layer. Identity and the empty tuple pass through the value. LayerFn invokes the supplied closure and its Debug implementation shows the type without printing captures. Stack applies its inner layer before the outer one. Tuples apply right to left via the generated implementations. The consumer controls closure effects and Debug implementations of constituent layers, so formatting a stack can still expose user data. The upstream unit test passed. I checked both identities, a borrowed stack and two-element tuple using noncommuting operations, each tuple size 1 through 16 using an increment per layer, and a captured string absent from LayerFn's debug output.

## untrusted 0.9.0

Archive SHA-256 `8ecb6da28b8a351d773b68d5825ac39017e680750f980f3a1a85cd8dd28a47c1`.

I read src/lib.rs, input.rs, reader.rs, no_panic.rs and tests/tests.rs. This dependency-free no_std library borrows byte slices without allocating. Input debug output omits byte contents. The private cursor starts at zero. Single-byte reads use get and advance on success only. Bulk reads check addition and get the subslice before committing the cursor. Skip follows the same bounds. Reading to the end can unwrap because normal reader methods preserve cursor at or below length. read_all rejects trailing input after a successful callback and the optional form forwards absence.

The parser callback must be trusted. read_partial does not undo consumption on error. Its subslice unwrap assumes the callback advances or preserves the cursor on the same input. Replacing the entire reader in the callback can violate that assumption and panic. This is no guarantee for arbitrary callback code. The supplied 13 integration tests passed. I also checked overflowing skip and overlong reads at nonzero offset, unchanged cursor on those failures, successful partial consumption, remainder, trailing input rejection and optional absence.

## want 0.3.1

Archive SHA-256 `bfa7760aed19e106de2c7c0b581b509f2f25d3dacaf737cb82ac61bc6d760b0e`.

I read src/lib.rs and benches/throughput.rs. The benchmark does not enter the deployed library. Giver and Taker share an Arc with four atomic states and a locked optional waker. SharedGiver observes status. poll_want returns on Want or Closed. Otherwise it acquires the task slot, compares and exchanges the observed state to Give, retries if changed, and replaces the waker when needed. Taker signals by swapping state and drains the slot when the old state was Give. The task lock serializes publication and draining. Wakes occur after releasing the lock. give consumes Want by compare-exchange. Dropping Taker signals Closed. The state operations and explicit try-lock orderings here use SeqCst.

Assume callers respect cancellation and provide ordinary executor wakers. Cloning a waker inside the guard must not re-enter the same lock. Spinning can delay progress under contention. I tested 100 cycles per consumer run with replacement wakers, a worker-thread signal, exactly one successful give, re-registration and drop cancellation, checking wake counts and poll results. This is not exhaustive interleaving analysis. The separate dependency try-lock 0.2.5 was built with dependency lint capping because this compiler flags its elided lifetime notation. This review makes no assessment of that crate's general interface or the benchmark's dev dependencies.
