# Provider accounts and routing

For model access use the current host's provider account settings. Signing in
to LingXi for Teams or Remote Control does not configure a model account.

- A **profile** identifies a connection and model catalog.
- An **account** is a credential identity on this host. Account order, enabled
  state, model permissions and health affect eligibility.
- An **execution binding** selects a concrete route. A retry can choose
  another eligible account. Check actual request status before attributing a
  failure or cost to an account.

Credentials stay with the native broker or secure store. Desktop supplies
them to Bridge over the trusted host channel. Keep keys and callback URLs out
of chat, shared files, App bundles and logs. A storage failure calls for
checking the broker. For rejected OAuth authentication, reconnect the
affected account. Preserve working accounts and the user's provider choice.

## CLI

Use `lingxi provider accounts` with the following arguments. Start with
`list PROVIDER` to get the actual account IDs and priority order.

| Intent | Arguments after `accounts` |
| --- | --- |
| Check an account | `test PROVIDER ACCOUNT_ID` |
| Add a key | `add PROVIDER --name NAME --api-key-stdin` or use `--api-key-secret-ref REF` for an existing secure-store slot. Supply exactly one source. |
| Authorize OAuth | `login PROVIDER --name NAME` for a new identity or `reconnect PROVIDER ACCOUNT_ID` for an existing one. Remote shells can use `--no-browser` and `--callback-stdin`. |
| Change selection | `enable` or `disable` followed by `PROVIDER ACCOUNT_ID`. For `reorder PROVIDER ID…` supply the complete ordered list. |
| End access | `logout PROVIDER ACCOUNT_ID` clears authentication. `remove PROVIDER ACCOUNT_ID` removes that account. |

For add/login use only an execution binding the provider advertises.
`--json` gives a machine-readable snapshot. Use `--expected-revision` on
mutations to catch concurrent edits. Re-read on conflict before changing
anything. Check [Models](models.md) when the account works but a model is
missing.

Check `apps/cli/host/src/commands/provider.rs`,
`apps/electron/src/main/provider-accounts.ts`,
Harness `crates/runtime/src/provider_accounts.rs` and `crates/llm-runtime/src/accounts`.
