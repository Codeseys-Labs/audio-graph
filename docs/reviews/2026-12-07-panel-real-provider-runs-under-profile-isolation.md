# Panel decision: real-provider runs under the end-to-end profile isolation (2026-12-07)

| | |
|---|---|
| Date | 2026-12-07 |
| Tracking issue | [#748](https://github.com/Codeseys-Labs/audio-graph/issues/748) |
| Issue decided | [#772](https://github.com/Codeseys-Labs/audio-graph/issues/772) |
| Issue filed from it | [#774](https://github.com/Codeseys-Labs/audio-graph/issues/774) |
| Code read | `master` at `7f001f9e` |

"Seat" means one panelist; "lab" means the organisation whose model held the
seat. Four seats from four labs each read the repository and the issues and
answered alone, without seeing another answer: GPT-6.2 Astra (OpenAI), Claude
Opus 5.5 (Anthropic), Gemini 4 Neon (Google) and Kimi K3.1 Pro (Moonshot AI).
No seat ran the app, a build or a test, and none touched a credential, a
keychain or a real application folder. The owner's standing instruction is that
an open design question is not sent to the owner: a panel decides and the
record says why. The tally was written by Claude Fable 5.2, which held no seat.

Statements about the code below are the seats' readings unless the section
"What the orchestrator checked" lists them.

## The question

The project checks itself with real-provider runs: a test kit drives a release
build through its embedded WebDriver while a real podcast plays, and real
speech-to-text and language-model providers are called. Until 2026-12-06 such a
run set only a data root and the app read the install's own settings and saved
provider keys by itself.

[#755](https://github.com/Codeseys-Labs/audio-graph/pull/755) then made an
isolated profile mandatory for every end-to-end build. A profile redirects every
root, uses a file credential backend inside the profile and never touches the
desktop keychain. That is item 6 of the
[decision of 2026-11-29](2026-11-29-panel-storage-and-credential-decisions.md),
and it closed [#636](https://github.com/Codeseys-Labs/audio-graph/issues/636).
Neither considered real-provider runs. The first real run of Goal 6 stopped at
startup (#772), and setting a profile alone would not have helped: a fresh
profile has no provider selection and no key.

**By what route does a real-provider run get its provider settings and its
provider keys, and is that built now or does Goal 6 close at the measurement?**

Rules that bound every answer: keys are used only through the app's own
credential code; no agent and no script reads, prints, copies or exports a key;
no test and no end-to-end run writes to the real folders or the keychain.

## What all four seats chose

- **The app itself reads the saved keys, read-only, behind an explicit switch.**
  Nothing is copied into the profile, nothing is handed in from outside, and
  the owner does nothing by hand.
- **The switch works only in an end-to-end build with a valid profile.** In any
  other case it is an error at startup, before the logger and before any
  writer. CI never sets it, and the repository's own end-to-end configuration
  removes it.
- **The normal credential load cannot be reused.** It writes while it reads: it
  rewrites the state file, imports entries from the legacy file into the
  keychain, clears superseded entries from the legacy file, and its directory
  lookup creates the directory. The read-only route is a separate reader.
- **Every credential write is refused while the switch is on**, with a closed
  code, before any store is called. Nothing is written to the install, to the
  keychain or to the profile's credential folder.
- **Rejected by all four:** a build without the profile requirement (it reopens
  #636), and keys handed in at run time through the environment or a file
  (someone has to handle the key).
- **No command returns a key value** to the webview or the WebDriver: the
  credential commands return presence, a source label and closed codes, and
  the settings a command returns are redacted.

## Where the seats differed

| Question | Seats | Decision |
|---|---|---|
| What the reader reads for keys | One seat (Anthropic): the keychain only. Two seats (Google, Moonshot AI): the keychain, the state file and the legacy file, with the install's whole precedence applied in memory. One seat (OpenAI): two slots only, the keychain and the legacy file compared, and a refusal when they disagree. | **The keychain, and the state file for deletion marks. The legacy file is never opened.** See below. |
| Settings | Three seats: read the install's canonical `config.yaml`, read-only (one of them only a validated subset; one with inline secrets redacted, two with inline secrets as a refusal). One seat (Anthropic): the kit writes a pinned settings file into the profile and the app reads nothing of the install's settings. | **Read the install's `config.yaml`, read-only.** Inline credentials in it are a refusal, and so is a settings file in the profile (see "The decision, as built"). |
| A saved key sent to a destination the caller chose | One seat: bind every saved key to its provider's destination before the mode exists, which makes two pull requests. One seat: refuse saving settings while the mode is on. One seat: a separate issue; it is as open as it was before #755. One seat did not raise it. | **Refuse, while the mode is on, every command that would attach a saved key to a caller-supplied endpoint, and refuse saving settings. The general fix is #774.** |
| The switch in a normal build | Two seats: refuse to start. One seat: compiled out, so ignored. One seat: a second Cargo feature on top. | **Refuse to start.** A switch that is silently ignored cannot be told from one that works. |
| Now or later | Three seats: one pull request, now. One seat (OpenAI): two pull requests, so close Goal 6 at the measurement. | **One pull request, now.** If it cannot be kept to one reviewable pull request, the goal closes at the measurement. |

### Keys: why the keychain and the deletion marks, and nothing else

On a question of how much secret material a test build may read, the decision
takes what every seat accepts and adds only what safety needs.

- **Every seat reads the keychain.** Two would also read values from the legacy
  plaintext file, to give a run exactly what the install would use.
- **Applying the install's precedence in a second place duplicates the rules
  that [#598](https://github.com/Codeseys-Labs/audio-graph/issues/598) and
  [#416](https://github.com/Codeseys-Labs/audio-graph/issues/416) are still
  changing.** A copy that drifts would hand a run a key the install would not
  use.
- **The deletion marks are needed.** A delete writes its mark first and may
  leave the keychain entry for later cleanup, so a reader that looked at the
  keychain alone could use a key the owner deleted. The state file holds key
  names, not values.
- **The cost is visible, not silent.** A key that lives only in the legacy file
  reads as missing. Where a hand-edited legacy entry overrides the keychain,
  the keychain's value is used and the provider may reject it. Both show at the
  smoke step, before a graded run. The remedy is to save that key once in the
  desktop app's Settings, which moves it into the keychain; it is not to widen
  the reader. The remedy needs a desktop app that saves to the keychain: its
  default, or `keychain_with_file_fallback` while the keychain accepts the
  save. With the file backend a save goes to the legacy file and the key still
  reads as missing (CodeRabbit's third pass on #775).

### Settings: why the install's file and not a pinned one

- **A run has to use the providers and models the owner uses**, and no agent
  may open the owner's settings to copy them into a template. A pinned file
  would be written from past reports and would fall back to defaults for every
  field nobody knew to set.
- **The minority's point stands:** a pinned file would make a run reproducible
  by hash. The run still records its providers and models from the app's own
  route display, as before.
- **Reading is safe to make read-only.** A canonical `config.yaml` that loads
  causes no write. The legacy `settings.json` import does write, so it is left
  out. Every settings write is refused while the mode is on, so the profile
  never holds a settings file and both launches of a run read the same one.

## The decision, as built

**The switch.** `AUDIOGRAPH_E2E_READ_INSTALL=read-only`. Any other value is an
error. It is checked in `run()` next to the profile check, before the crash
hook and the logger:

| Situation | Result |
|---|---|
| Unset | Today's behaviour, unchanged |
| Set in a build without `wdio-e2e` | Startup fails with a closed code |
| Set with a value other than `read-only` | Startup fails with a closed code |
| Set without a valid profile | Startup fails (the profile check already does this) |
| Set while `CI` or `GITHUB_ACTIONS` is set | Startup fails with a closed code |
| Set, valid, but the install has no canonical `config.yaml`, or it does not parse, or it carries inline credentials, or it selects AWS with credentials that belong to the machine | Startup fails with a closed code |
| Set, valid, but the profile already holds a settings file | Startup fails with a closed code |

**Keys.** A separate read-only reader in the credential module:

1. For each allowed key, one keychain read under the install's service name.
2. The install's state file, read without creating its directory, for deletion
   marks: a marked key reads as missing. A state file that cannot be read is an
   error, not an empty state.
3. `credentials.yaml` is not opened. No import, no cleanup, no presence
   bookkeeping.
4. Save, set and delete return a closed code before any store is called. The
   typed saver used by the example binary refuses in a profile.

**Settings.** When the mode is on, the app reads the install's canonical
`config.yaml`, under the desktop identifier, with the existing parser. It does
not read the legacy `settings.json` and never writes to the install. Inline
secrets are dropped from the copy it uses and usage reporting is off in it.
The profile's own settings file is never read in the mode, and startup refuses
a profile that holds one. The first version read the profile's file when it
existed; CodeRabbit's review of the pull request pointed out that such a file
could name an endpoint of its author's choice and receive a saved key through
the settings' own key selection (#774). The app cannot have written that file,
since every settings write is refused, so a profile that holds one is not a
run of this kit. Every settings write is refused while the mode is
on, with the closed code `storage_root/read_install_write_refused`: the save
command, the usage-reporting switch, and the app's own writes at startup, which
log the refusal and carry on with the settings in memory.

**Commands.** While the mode is on, a command that takes an endpoint or a base
URL from its caller does not fall back to a saved key: the seven connection-test
and catalog commands of that kind share one helper that refuses with
`audience_not_allowed` before a key is loaded. A key typed in the same request
still works. A command that calls a provider's own fixed URL is not of that
kind and keeps its saved key.

**Credentials that belong to the machine.** Added after an independent
read-only review of the pull request by Kimi K3.1 Pro, which found two routes
around the reader. Some provider settings do not use the app's store at all:

- AWS with the default credential chain or a named profile lets the AWS SDK
  take credentials from the environment, the shared AWS files or a single
  sign-on cache, which the SDK also rewrites when it refreshes a token.
- Gemini through Vertex AI signs in with application default credentials or a
  service-account file.

The decision is that keys go only through the app's reader, so the mode refuses
both, each with a closed code:

- Startup fails when the install's settings select AWS that way for
  speech-to-text or for the language model.
- The one function that builds an AWS configuration refuses those two sources
  before the SDK is asked for anything, and the AWS profile list opens no file.
- The Vertex route refuses when a Gemini session starts. It is refused at use
  and not at startup because the Gemini settings are stored whether or not a
  run uses them.

With AWS access keys the SDK may still read the machine's shared AWS
configuration for settings other than credentials, as it does in every build.

**The kit.** A fresh profile per run inside the run's folder; the data root and
the logs move under it. The kit sets the profile and the switch, clears the
inherited webview folder variable, and compares the real folders before and
after with the repository's metadata fingerprint. With this route nothing in
the real folders may change, so "unchanged" is now required on every machine.
An offline test fails when the kit does not set a variable the build requires.

## Exposure

| Where a key exists | This route | A real-provider run before #755 | A normal install |
|---|---|---|---|
| At rest | Keychain and any existing legacy file; no new copy; profile credential folder empty | The same, and the state file rewritten at every launch | The same as before #755 |
| In the process | As in a normal install | The same | The same |
| Returned over IPC or WebDriver | Never | Never | Never |
| Sent to a destination the caller chose | Refused while the mode is on | Open | Open to script inside the app's own webview (#774) |
| Writes to the install or the keychain | None | State file at every launch; imports and cleanup possible | The same as before #755 |

The embedded WebDriver listens on the local machine without authentication.
During a run any local process can invoke commands. With the refusals above it
can start and stop sessions with the owner's providers; it cannot obtain a key
or redirect one. It can still point the session's language-model requests at
an endpoint of its own with a key of its own (`configure_api_endpoint`): that
moves transcript text, not a key, and belongs to #774.

## What the orchestrator checked

- `credential_backend_mode()` returns the file backend whenever the profile
  variable is present (`src-tauri/src/credentials/mod.rs`).
- The keychain backend's `load` and `get` only read; `load_with_source` on the
  default backend marks presence, imports from the legacy file and finishes
  superseded entries.
- A delete writes its mark before either store is touched, and keychain cleanup
  can be deferred.
- `load_settings_from_paths_with_status` does not write when a canonical
  `config.yaml` loads; the legacy import path does.
- Neither `classify_endpoint_audience` nor `saved_credential_key_for_endpoint`
  has a call site under `src-tauri/src/`; the OpenRouter commands take a
  caller's `base_url` and only trim it.
- The front end reaches `save_settings_cmd` from the Settings controller
  (through the store) and from Express Setup, in both only on a Save click. A
  session that opens neither never saves settings.

Not checked by anyone, because no one may look: which keys on the test machine
are in the keychain and which only in the legacy file. The smoke step answers
it with closed codes.

**Answered by the run of 2026-12-07.** The dry run and the graded run both
started at the first attempt
([report](../ops/real-session-run-2026-12-07-goal6-podcast.md)). The keys the
route needs were read from the keychain, the app's startup probe settled, and
a real session streamed for 25 minutes. The real folders were unchanged
afterwards. None of the conditions below occurred. No operating-system prompt
was seen; the operator could not watch the screen, and a denied read would not
have let the route settle.

## What would reopen this

- The smoke step reports a needed key as missing or rejected for a legacy-file
  reason. Then the owner saves that key once in Settings; the reader stays as
  it is.
- The smoke step stops because the install selects AWS with credentials that
  belong to the machine. Then the owner chooses access keys, or another
  provider, in Settings; the mode does not widen to the machine's credentials.
- A keychain read from the differently identified end-to-end binary prompts or
  is denied.
- The work does not fit one reviewable pull request. Then Goal 6 closes at the
  measurement and this route is scheduled under #772.
