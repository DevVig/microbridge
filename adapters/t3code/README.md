# T3 Code adapter

The T3 Code integration runs inside `microbridged`; this directory documents
its host contract and replaces the former idle Node scaffold.

## Pairing

1. Enable T3 Code in **Microbridge Settings → Integrations**.
2. In T3 Code, open **Settings → Connections**, enable **Network access**, then
   create a one-time link under **Authorized clients**.
3. Paste the link into Microbridge. The one-time token is exchanged immediately.
4. The resulting bearer credential is stored in macOS Keychain under
   `ai.microbridge.t3code` and is removed by **Remove**.

Legacy paired servers expose controls through these endpoints:

- `GET /api/orchestration/shell` for lifecycle snapshots.
- `GET /api/orchestration/threads/:threadId` for pending approval identity.
- `POST /api/orchestration/dispatch` for approval and interrupt commands.
- `t3code://threads/:environmentId/:threadId` to open the owning thread.

It never reads T3 Code databases, bootstrap credentials, or desktop internals.

The legacy controls are pinned to T3 server bases `0.0.28` and `0.0.29`
(including `*-nightly.…` builds of those bases) against upstream contract
commit `5d34f9ff235115d43a6cb4b4561d10badf218b87`.
The adapter opens threads with T3 Code's semantic deep link. Reasoning effort
stays disabled because the current paired HTTP snapshot includes the selected
value but not the provider/model option descriptors needed to choose the next
valid level safely. Microbridge does not fake this with key presses or private
desktop state.

T3 Code `0.1.14-nightly.20261204.5734` advertises orchestration protocol 2.
Microbridge uses its versioned shell snapshot with a read-only pairing scope
for lifecycle lights. This mode leaves hardware commands unavailable.
Microbridge uses the shell contract from [commit `8e685b0`](https://github.com/pingdotgg/t3code/tree/8e685b0d1efa5ccb7e353e885af3012448c9a603).

Other server versions report **Incompatible**. Authentication failures return
to **Needs setup**. Transport failures show **Connecting** and retry with
the existing paired credential.
