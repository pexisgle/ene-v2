# ene-host verification map

Start each run with a fresh [scratch host](../SKILL.md#launch) and a passing
[doctor](../SKILL.md#doctor). The default character and companion both have ID `ene`.
On Linux, follow the [Bash walkthrough](../references/linux.md) to run all five
features on one host. The PowerShell recipes use the `ene` command and `$evidence`
directory set up in [Drive](../SKILL.md#drive).

- [Connection and synchronization](connection.md) covers authenticated discovery, the event stream, and reconnecting after a restart.
- [Companion profile](companion-profile.md) covers editing the display name, retrying a save, and persistence.
- [Provider and model setup](provider-setup.md) covers adding a provider, listing models, probing, and assigning a dialogue model.
- [Text conversation](text-conversation.md) covers sending a message, matching its reply, and reopening history.
- [Approval policy](approval-policy.md) covers saving and reading the owner's free-text policy.

The CI journey `approved_stdio_mcp_result_reaches_conversation_history` starts a local
model fixture and a stdio echo server, answers the host's approval card, and reads the
reply from conversation history. Run it with Python available using
`cargo nextest run -p ene-host --run-ignored only -E 'test(approved_stdio_mcp)'`.

Record the sub-feature ID, entry point, request, and response or event. For a mutation,
record a separate read and any persistence or side effect the recipe asks for. Treat unmet
preconditions as failures to complete that journey and record the attempted step. When
checking a desktop entry point, launch with a scratch `--config-dir`, follow its actual controls,
and capture its visible response as well as the host readback.
