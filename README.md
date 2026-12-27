# musubi-sync

Open-source sync core that brings calendars, tasks and contacts from Google,
Apple iCloud and generic CalDAV/CardDAV servers into one store and gives
applications fast reads, writes and a change feed. Musubi is built on top of it.
Microsoft and keeping one record in several places at once are planned.

Status: phases 1 to 3 are implemented: reading Google, iCloud and
CalDAV/CardDAV, and writing to the one place a record lives in. The node,
`musubi-syncd`, runs in [Pilot A](docs/plan/pilot-a.md) on real accounts.
[Phase 4](docs/plan/phase4.md) (several places) has not started.
See [docs/architecture/proposal.md](docs/architecture/proposal.md) (Czech),
the plans in [docs/plan](docs/plan) and [CONTRIBUTING.md](CONTRIBUTING.md).

License: MIT.
