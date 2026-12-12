# Přechod Musubi na musubi-sync: co chybí

Stav k 11. 12. 2026. Musubi = `~/workspace/musubi` (release 0.2.21), jádro = `~/workspace/musubi-sync` (HEAD `9ef217d`, fáze 3 bez K8 a K11). Plán: přechod najednou ve fázi 8 (`docs/architecture/proposal.md` 11.1 ř. 907, 11.4 „druhé kolo"). Cesty bez prefixu `musubi:` jsou v musubi-sync.

## Shrnutí

- Jádro dnes umí **Google (Calendar, Tasks, People) a CalDAV/CardDAV včetně iCloudu: čtení, zápis na jedno umístění, konflikty, nejisté výsledky**. Chybí: Microsoft (fáze 7, žádný kód), více umístění (fáze 4), pravidla (fáze 5), `local` poskytovatel a vlastní kalendáře (fáze 6), RSVP/organizátor (K8 neuzavřený, čeká na T9), operace s kolekcemi a „tento a následující" (mimo fázi 3, R15), import hotového OAuth grantu, mazání účtu přes API, kontejner a nasazení.
- Microsoft je v produkci druhý nejpoužívanější poskytovatel. **Bez fáze 7 nejde přepnout bez regrese.** To je kritická cesta.
- Minimální přepnutí: **fáze 3 (vč. K8) + 4 + 7 + položky mimo fáze z oddílu 4**. Fáze 5 a 6 jdou nahradit logikou v Musubi (Musubi drží vlastní kalendáře, členství a fan-out). Free/busy, OIDC i federaci jde odložit.

---

## 1. Inventura Musubi dnes

### 1.1 Rozsah kódu

| Oblast | Cesta | Řádky prod / test |
| --- | --- | --- |
| sync engine, adaptéry, outbox | `musubi: apps/api/src/sync/` (180 souborů, 102 v `adapters/`) | 20 744 / 39 261 |
| poskytovatelé | `musubi: packages/provider-{google,caldav,microsoft}` | 1 343 / 1 250 / 581 |
| runtime + kodek | `musubi: packages/sync-runtime`, `packages/sync-codec` | 8 859 / 804 |
| DB dotazy | `musubi: packages/db/src/queries` | 14 366 |
| referenční sync | `musubi: apps/sync-reference` | 3 363 |
| schéma | `musubi: packages/db/src/schema.ts` | 1 384 |

Jen Microsoft adaptér `musubi: apps/api/src/sync/adapters/microsoft.ts` má 1 693 neprázdných řádků.

### 1.2 Využití (produkční sondy)

| Zdroj | Údaj |
| --- | --- |
| `musubi: backups/codex-grafana-triage-20261029/db-readonly-probe.json` | read-work řádky: Google 21 discovery / 71 events / 25 tasks; **Microsoft 7 / 21 / 24**; CalDAV 2 discovery / 6 komponent. Dokončená doručení: Google events 34, Microsoft events 6, Google tasks 1. Všechny vazby mají refresh token |
| `musubi: backups/codex-release-hardening-20261027/production-db-live-inventory.json` | 277 kalendářů, 2 251 úkolů, 2 232 task mappings, 2 247 memberships (u úkolů); fronta událostí: Google 30, Microsoft 6 |
| `musubi: backups/codex-publication-0214-20261103/production-verification/support-followup.json` | event mappings na účet 0–3 171 (typicky stovky až ~1 800) |

Závěr: Google dominuje, **Microsoft je podstatný (události i To Do)**, CalDAV/iCloud je malý. Kontakty Musubi nepoužívá (žádný CardDAV, vCard ani People kód).

### 1.3 Schopnosti

| Schopnost | Musubi dnes | Odkaz |
| --- | --- | --- |
| Google Calendar R/W | ano; scopes `calendar.events`, `calendar.calendarlist`, `calendar.calendars` (+ `tasks`) | `musubi: apps/web/src/calendar/connections.ts:19-29`, `docs/google-oauth-verification.md:14-34` |
| Google Tasks R/W | ano | `musubi: apps/api/src/task_routes.ts:30-50` |
| Microsoft Graph kalendář + To Do | ano; `Calendars.ReadWrite`, `Tasks.ReadWrite`; přesuny mezi kalendáři Outlooku | `musubi: sync/adapters/microsoft.ts`, `handlers/outlook_moves.ts`, tabulka `outlookMoves` (`schema.ts:1278`), `index.ts:353` |
| CalDAV / iCloud | ano, heslo aplikace AES-GCM v `caldavAccounts.encryptedPassword` | `schema.ts:1168`, `index.ts:540-550` |
| Kontakty | ne | — |
| Mechanika čtení | polling 5 min bez webhooků, plná sada změn, upsert po položkách | `musubi: index.ts:591-602`, `sync/adapter.ts:279-293`, `sync/engine.ts:244-282` |
| Mechanika zápisu | outbox `eventOutbox` (10 stavů vč. `unconfirmed`, `uncertain`) a `taskOutbox`, obnova po 15 s | `schema.ts:937`, `:999-1012`, `:1073`, `sync/background.ts:3` |
| Úpravy série (tento / následující / vše) | ano | `index.ts:347` (`/events/:id/scope`), tabulka `eventScopeOperations` (`schema.ts:1267`) |
| Připomenutí u poskytovatele | ano | `index.ts:349` |
| RSVP a organizátor | ano (Google, CalDAV, iCloud) | `index.ts:350,356-357`, adaptéry `google_rsvp*`, `caldav_rsvp*`, `icloud_organizer*` |
| Vlastní kalendáře Musubi (bez poskytovatele) | ano, primární model | `calendars` `schema.ts:236`, `events` `:266`, `tasks` `:324` |
| Událost ve více kalendářích (link/fork) | ano | `calendarEvents` `schema.ts:660`, `handlers/events.ts:505-537` (link), `:539` (fork), task link/fork `task_routes.ts:49-50` |
| Zrcadlení kalendáře k poskytovateli | ano: `externalCalendars` váže kalendář Musubi na kalendář poskytovatele; fan-out do ostatních kalendářů | `schema.ts:838`, `packages/db/src/queries/event-outbox-fanout.ts`, `sync/google_shared_create_delivery.ts` |
| Sdílené kalendáře, členství, role | ano: invite tokeny, členové, role, kick | `calendarInvites` `:571`, `calendarMembers` `:618`, `permissions.ts` (`assertCan`), `handlers/invites.ts:15-45`, `index.ts:404-460` |
| Federace Musubi↔Musubi | ano: shadow účty, member tokeny, gateway | `docs/adr/ADR-005-federation-gateway.md`, `apps/api/src/federation_*.ts`, `index.ts:263-305`, `memberTokens` `:1195`, `musubiAccounts` `:1214` |
| Free/busy | Google availability za příznakem `GOOGLE_AVAILABILITY_ENABLED` (výchozí `false`, `musubi: .env.example:33`); 20 zdrojů, 42 dní | `handlers/availability.ts`, `index.ts:378-380`, `availabilityAccounts` `:1301` |
| Plánovací ankety | ano (čistě aplikační) | `schedulingPolls*` `schema.ts:450-519` |
| Připomínky, push, notifikace | ano (aplikační) | `eventReminders` `:734`, `pushSubscriptions` `:762`, `pendingNotifications` `:790` |
| Real-time ke klientům | SSE `/api/stream` | `handlers/stream.ts` |
| Auth | better-auth: e-mail, OTP, Google, Microsoft, Apple; OAuth tokeny šifrované `encryptOAuthTokens` (klíč = auth secret), sync je čte přímo | `musubi: packages/auth/src/lib/auth.ts:100-190`, `apps/api/src/tokenCrypto.ts` |

---

## 2. Schopnosti proti fázím jádra

Legenda „dnes": **ano** = ověřeno v kódu, **část** = jen něco, **ne** = kód chybí.

| Schopnost Musubi | Fáze jádra | Dnes v musubi-sync | Důkaz / poznámka |
| --- | --- | --- | --- |
| Google Calendar čtení + push | 1 | ano | `crates/musubi-google`, `POST /v1/webhooks/google` (`crates/musubi-syncd/src/lib.rs:264`) |
| Google Tasks čtení/zápis | 2/3 | ano | K5 (`cb438cf`), index výskytů úkolů K12 |
| CalDAV/iCloud čtení/zápis | 2/3 | ano | `crates/musubi-dav`, K6 (`0339355`), `POST /v1/accounts/dav` (`lib.rs:250`) |
| Zápis entity (create/update/delete) | 3 | ano | `POST /v1/mutations` (`lib.rs:276`), `Op` `crates/musubi-syncd/src/write.rs:188-191` |
| Konflikty, nejisté výsledky | 3 | ano | `lib.rs:258-261`, `ResolveRequest` `write.rs:489` |
| Jednotlivý výskyt série | 3 | ano (Google) | `7ebde2b` |
| „Tento a následující", operace s kolekcemi (vytvoř/smaž kalendář) | — (mimo fázi 3, `docs/plan/phase3.md:770` R15) | **ne** | Musubi zakládá kalendáře u poskytovatele (`musubi: sync/adapter.ts:385-396`) a dělí série (`/events/:id/scope`). **Není v žádné fázi.** |
| RSVP vlastní odpovědi | 3 (K8) | část | kontrola `not_own_attendee` `write.rs:256-278`; Google `sendUpdates` `crates/musubi-google/src/write.rs:7,462`; K8 čeká na T9 a účty od vlastníka (`phase3.md:580-588`), `live-t9.md` neexistuje |
| Změny organizátora, CalDAV plánování (RFC 6638) | 3 (K8, K6) | část | `NoSchedulingChannel` `crates/musubi-model/src/mutation.rs:35,59`; DAV `schedule-outbox` se jen rozpozná (`crates/musubi-dav/src/discover.rs:223`), schopnost se neukládá; Google `SchedulingMode::ProviderSide` `musubi-google/src/provider.rs:737` |
| Připomenutí | 3 (pole), 4 (pole umístění) | část | `alerts` v modelu (`musubi-model/src/event.rs:108`), kodeky Google i iCal; per-umístění až ve fázi 4 |
| Událost ve více kalendářích, link/fork, zrcadlení | 4 | **ne** | `placement.rs`: ve fázi 1–3 vždy jedno hlavní umístění |
| Přesun mezi kalendáři (Outlook moves) | 4 (připojení/odpojení) | ne | — |
| Automatické zrcadlení A → B, maska „Obsazeno" | 5 | ne | Musubi to dnes dělá fan-outem; jádro bez pravidel by to nechalo na aplikaci |
| Vlastní kalendáře bez poskytovatele | 6 (`local`) | ne | proposal ř. 197, 1642 |
| Pozvánky mezi lidmi na serveru | 6 | ne | Musubi má jiný model (členství), viz 3 |
| Microsoft Graph kalendář, To Do, Outlook moves | 7 | **ne** (žádný crate, grep bez výsledku) | předem živé testy T1, T3–T7 |
| Free/busy | 8 | ne | jen úroveň přístupu `FreeBusyReader` (`musubi-google/src/provider.rs:645`) |
| OIDC/JWT z vnějšího IdP | 8 | ne | pro Musubi nepotřeba |
| Členství, role, invite odkazy | žádná (zůstává v aplikaci, proposal 10.2 „Co nepřebírat") | — | sdílení ke čtení fáze 9, se zápisem fáze 12 |
| Federace Musubi↔Musubi | 10 (podmíněná, jiný model) | ne | ADR-005 gateway je nezávislý na syncu |
| Kontakty | 2/3 | ano | Musubi je nepoužívá |
| Klíče API, krátkodobé tokeny | 1 | ano | `POST /v1/tokens` `lib.rs:262`, `tokens()` `lib.rs:687-724` (jen volající s klíčem API) |
| Proud změn (SSE) | 1 | ano | `/v1/changes`, `/v1/stream` (`lib.rs:257,285`) |
| Mazání účtu | 1 (engine) | část | `SyncEngine::remove_account` `crates/musubi-engine/src/lib.rs:578`, **bez HTTP route** (žádné `DELETE /v1/accounts/{id}`) |
| Import hotového OAuth grantu („aplikace předá grant", kap. 7) | 1 dle návrhu | **ne** | `crates/musubi-syncd/src/oauth.rs` umí jen vlastní PKCE tok |

---

## 3. Minimum pro přepnutí

### 3.1 Co musí jádro mít

| # | Položka | Fáze | Proč nutné |
| --- | --- | --- | --- |
| M1 | K8 RSVP + organizátor (Google, CalDAV), T9 | 3 | Musubi to má v produkci; bez toho regrese |
| M2 | Více umístění: link/fork, připojení/odpojení, rozeslání, mazání | 4 | `calendarEvents`, zrcadlení `externalCalendars`, Outlook moves |
| M3 | Microsoft Graph: kalendář, To Do, subscriptions, přesuny | 7 (bez kontaktů) | druhý nejpoužívanější poskytovatel |
| M4 | Operace s kolekcemi (vytvoř/přejmenuj/smaž kalendář) | **žádná** | Musubi zakládá kalendáře u Googlu/Graphu/CalDAV |
| M5 | „Tento a následující" (rozdělení série) | **žádná** | `/events/:id/scope` |
| M6 | Import grantu + `DELETE /v1/accounts/{id}` | 1 (nedokončené API) | migrace tokenů bez opětovného přihlášení; odpojení účtu |

Fáze 4 je navržená pro Google a DAV; M2 musí platit i pro Graph, takže pořadí 3 → 4 → 7.

### 3.2 Co zůstane v Musubi (dočasně nebo trvale)

| Věc | Řešení při přepnutí | Nahrazeno jádrem |
| --- | --- | --- |
| Vlastní kalendáře, události a úkoly bez poskytovatele | dál v Postgresu Musubi | fáze 6 (`local`), pokud se vlastník rozhodne přesunout |
| Členství, role, invite odkazy, oprávnění | trvale v Musubi (proposal 10.2) | nikdy; fáze 9/12 jen jako alternativa |
| Zrcadlení kalendáře Musubi → poskytovatel | Musubi volá `POST /v1/mutations` na umístění uživatele („aplikace zapisuje za oba", proposal 14.10) | fáze 5 |
| Federace (gateway ADR-005) | beze změny | fáze 10 jiným modelem |
| Ankety, připomínky, push, stránky, štítky | trvale v Musubi s klíčem `entity.id` (proposal 11.4) | — |
| Free/busy (za příznakem, výchozí vypnuto) | **vypustit** do fáze 8, nebo dočasně volat Google API s tokenem z jádra (nejde: jádro tokeny nevydá) | fáze 8 |

### 3.3 Co odpadá

- Celý `apps/api/src/sync`, `packages/provider-*`, `packages/sync-runtime`, `packages/sync-codec`, `apps/sync-reference` (~37 000 řádků produkčního kódu) a tabulky `externalEvents`, `externalEventTombstones`, `eventOutbox`, `taskOutbox`, `externalTasks`, `syncRead*`, `outlookMoves`.
- Polling smyčka `musubi: index.ts:591-602` a obnova outboxu po 15 s.

---

## 4. Práce na přepnutí, která není v žádné fázi

| # | Práce | Obsah | Kde | Odhad |
| --- | --- | --- | --- | --- |
| P1 | Účty → tenanti | 1 uživatel Musubi = 1 tenant (proposal 11.4 „Tenant je jeden člověk"); `POST /v1/admin/tenants` + klíč API na tenanta, uložit do Musubi šifrovaně. Shadow uživatelé federace (`user.isExternal`) tenanta nedostanou | skript v Musubi | S |
| P2 | Migrace tokenů | Google/Microsoft: dešifrovat z `account` (`tokenCrypto.ts`), předat jádru přes M6. **Refresh token je vázaný na OAuth klienta** → jádro musí běžet se stejným client id/secret jako Musubi (Google i Microsoft) a s redirect URI jádra registrovaným u téhož klienta. Granty Musubi nemají `contacts` → jádro hlásí `MissingScope` (`musubi-google/src/provider.rs:265-295`), což je v pořádku. CalDAV: dešifrovat `encryptedPassword`, zavolat `POST /v1/accounts/dav` | jádro (M6) + skript | M |
| P3 | Výběr kolekcí | `externalCalendars` říká, které kalendáře poskytovatele uživatel synchronizuje; jádro zjistí všechny. Musubi musí kolekce mapovat a filtrovat (nebo jádro přidá „neodebírat kolekci") | Musubi / jádro | S |
| P4 | Mapa id | Musubi `events.id`/`tasks.id` (uuid) → `entity.id` jádra (26 znaků, `musubi-model/src/id.rs`). Spárovat po úvodním syncu přes klíč u poskytovatele (`externalEvents.externalEventId` + kalendář ↔ `ItemView.key`, `musubi-model/src/store.rs:952-962`), pak přepojit `calendarEvents`, `eventReminders`, `eventShares`, `eventUsers`, ankety, notifikace. Nespárované položky (neodeslané z outboxu) před přepnutím doručit nebo zahodit | skript + verifikační report | L |
| P5 | Dojet outbox Musubi | Před přepnutím zastavit zápisy, dojet `eventOutbox`/`taskOutbox` do konečného stavu (`uncertain` vyřešit), teprve pak úvodní sync jádra | runbook | S |
| P6 | Klient API | TS klient pro `/v1/*` (typy z kontraktu, mutace s idempotencí, resolve, SSE s kurzorem). Generovat z jednoho zdroje (OpenAPI nebo sdílené typy), ne ručně psaný seznam | nový balíček `musubi: packages/sync-client` nebo v jádru | M |
| P7 | Přepojení API Musubi | handlery událostí/úkolů/připojení volají jádro místo DB+outboxu; SSE Musubi napájet z `/v1/stream` | Musubi | L |
| P8 | Nasazení | musubi-sync nemá Dockerfile ani compose (jen `.github/workflows/ci.yml`). Potřeba: image, služba v `musubi: docker-compose.dokploy.yml` za Caddy (`/v1/oauth/*/callback`, `/v1/webhooks/*` musí být veřejné kvůli push), persistentní volume pro `data_dir` a `accept_log_dir`, **právě jedna replika** (zámek data_dir, SQLite), konfigurační JSON jako secret (`crates/musubi-syncd/src/config.rs:1-19`), zálohy přes `POST /v1/admin/backup` | Musubi repo + jádro | M |
| P9 | Auth model | Server Musubi drží klíč tenanta (scope write) a jádro volá jen ze serveru; mobil/web dostávají buď proxy přes Musubi, nebo krátkodobý token (`POST /v1/tokens`, max `TOKEN_TTL_MAX`) pro přímé SSE. Admin klíč jen pro provisioning | Musubi | S |
| P10 | Rollback | Postgres snapshot + vypnutí jádra; dokud se nepíše přes jádro, jde zpět. Po prvních zápisech přes jádro je rollback jen dopředný | runbook | S |
| P11 | Shoda scopes a OAuth ověření Google | jádro žádá `calendar.readonly`, `calendar.events`, `tasks`, `contacts` (`oauth.rs`); Musubi má ověřené jiné tři Calendar scopes. Sjednotit, jinak nové ověření aplikace u Googlu | jádro (konfigurovatelné scopes) | S, ale dlouhá lhůta u Googlu |

---

## 5. Rizika a otevřená rozhodnutí

### 5.1 Rizika

| Riziko | Dopad | Zmírnění |
| --- | --- | --- |
| Fáze 7 (Graph) je velká a závisí na živých testech T1, T3–T7 | posouvá přepnutí | začít T1 souběžně s fází 4; omezit fázi 7 na kalendář + To Do |
| Refresh tokeny vázané na OAuth klienta | ztráta připojení všech uživatelů | jádro použije klienty Musubi (P2); zkouška na stagingu se zkopírovaným tokenem |
| Mapa id má mezery (položky jen v outboxu, duplicity) | ztráta poznámek, připomínek, členství u událostí | dojet outbox (P5), report nespárovaných před přepnutím |
| Jedna instance SQLite | výpadek = výpadek syncu | zálohy, health check; SLA verze s Postgresem je pozdější práce (11.4) |
| Scopes Google (P11) | nové ověření aplikace | nechat jádro žádat stávající scopes Musubi |
| Úpravy série „tento a následující" a kolekce v žádné fázi | tichá regrese | přidat do fáze 4 jako výslovné položky |

### 5.2 Rozhodnutí vlastníka

**R1. Kdy přepnout vzhledem k Microsoftu?**
- A) až po fázi 7 (plná parita). 
- B) po fázi 4; Microsoft dočasně dál přes starý engine Musubi (dva enginy vedle sebe). 
- C) po fázi 4; Microsoft vypnout do fáze 7.
- **Doporučení: A.** B je přesně „postupné nahrazování", které vlastník odmítl, a drží 20 000 řádků navíc; C uživatelům Outlooku rozbije aplikaci (21 events / 24 tasks řádků ve vzorku).

**R2. Fáze 5 a 6 před přepnutím?**
- A) ano, obě. 
- B) ne; Musubi drží vlastní kalendáře a fan-out zrcadlení dělá voláním `POST /v1/mutations`. 
- C) jen fáze 5.
- **Doporučení: B.** Zkrátí kritickou cestu o dvě fáze; Musubi tu logiku dnes má. Přesun do jádra později bez změny dat u poskytovatelů.

**R3. Kde žijí vlastní kalendáře Musubi (bez poskytovatele)?**
- A) dál v Postgresu Musubi. 
- B) v jádře jako `local` (fáze 6). 
- **Doporučení: A** pro přepnutí, B rozhodnout až s fází 6 (proposal 11.4 to odkládá do fáze 8).

**R4. Členství v kalendářích.**
- A) zůstává v Musubi trvale. 
- B) nahradit pozvánkami (fáze 6) a sdílením (fáze 9/12). 
- **Doporučení: A.** Jádro je pro sdílení se zápisem nemá do fáze 12; proposal 10.2 je výslovně nepřebírá.

**R5. Migrace OAuth.**
- A) import grantů (M6) se stejnými OAuth klienty. 
- B) všichni se znovu přihlásí k poskytovatelům. 
- C) Musubi zůstane vlastníkem tokenů a jádru je půjčuje.
- **Doporučení: A.** B ztratí část uživatelů; C jde proti kapitole 7 (OAuth v jádru).

**R6. Jak klienti mluví s jádrem.**
- A) jen přes server Musubi (proxy, klíč tenanta na serveru). 
- B) klienti přímo s krátkodobým tokenem (čtení + SSE), zápisy přes Musubi. 
- C) klienti přímo na vše.
- **Doporučení: A pro přepnutí**, B jako optimalizace latence později. Oprávnění Musubi (členství, role) musí kontrolovat Musubi, takže zápisy stejně jdou přes něj.

**R7. Free/busy.**
- A) vypustit do fáze 8. 
- B) přidat free/busy do jádra před přepnutím. 
- **Doporučení: A**, příznak je ve výchozím stavu vypnutý. Ověřit v produkčním env, že je vypnutý i tam.

**R8. Operace s kolekcemi a „tento a následující" (M4, M5).**
- A) přidat do fáze 4. 
- B) samostatná fáze „3b" hned po fázi 3. 
- C) dočasně vypnout v Musubi.
- **Doporučení: A** (obojí souvisí s umístěními a úpravou série; C je viditelná regrese).

**R9. Nasazení.**
- A) služba ve stejném Dokploy stacku jako Musubi, interní síť, veřejné jen callback a webhook cesty přes Caddy. 
- B) samostatný stack / host. 
- **Doporučení: A**: jedna záloha, jeden runbook; SQLite stejně vyžaduje jednu repliku.

**R10. Klient API.**
- A) TS balíček v Musubi. 
- B) TS klient publikovaný z repozitáře musubi-sync (generovaný z kontraktu). 
- **Doporučení: B**: jádro je open source pro třetí strany (11.4), klient patří k API; Musubi ho jen používá.

### 5.3 Přijatá rozhodnutí

| | Rozhodnutí | Pozn. |
|---|---|---|
| R1 | **A**: přepnout až po fázi 7 | podle doporučení |
| R2 | **A**: fáze 5 i 6 před přepnutím; vlastní kalendáře, pozvánky i zrcadlení převezme jádro | proti doporučení (B) |
| R3 | **B**: vlastní kalendáře v jádře jako `local` (fáze 6) | plyne z R2 |
| R4 | **B**: členství nahradí pozvánky (fáze 6) a sdílení | plyne z R2 |
| R5 | **B**: všichni se znovu přihlásí, import grantů se nedělá | proti doporučení (A); M6 odpadá |
| R6 | **A**: klienti jen přes server Musubi (proxy) | podle doporučení |
| R7 | **A**: free/busy až ve fázi 8 | podle doporučení; ověřit vypnutý příznak v produkci |
| R8 | **A**: operace s kolekcemi a „tento a následující" ve fázi 4 | podle doporučení |
| R9 | **A**: stejný Dokploy stack, interní síť | podle doporučení |
| R10 | **B**: TS klient publikovaný z musubi-sync | podle doporučení |

R2 až R4 mění kapitolu 3: minimum pro přepnutí zahrnuje fáze 4 až 7 a v Musubi po přepnutí nezůstane vlastní engine ani zrcadlení.

---

Neověřeno: přesné počty uživatelů a účtů v produkci (sondy obsahují jen vzorky práce a počty kalendářů a úkolů), hodnota `GOOGLE_AVAILABILITY_ENABLED` v produkci, interní detaily Microsoft adaptéru Musubi nad rámec proposal 10.1/10.2.
