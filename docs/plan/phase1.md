# Fáze 1: Důkaz jádra — implementační plán

Stav: návrh plánu, 11. 11. 2026. Vychází z [návrhu architektury, revize 7](../architecture/proposal.md) a z výsledků [fáze 0](../research/phase0/). Co není ověřené, je označeno **(neověřeno)**.

## 1. Cíl a kritéria hotovosti

Fáze 1 dokazuje, že jádro unese čtecí cestu pro Google Calendar rychle a bez ztráty dat. Zápisy k poskytovatelům nejsou. Entity a umístění ale jsou v datech i v API od začátku; každá entita má zatím právě jedno umístění.

Kritéria jsou převzatá z kapitoly 11.1 návrhu. Každé má v plánu test, který ho dokazuje:

| Kritérium | Kde se dokazuje |
| --- | --- |
| první data do 1 s od připojení účtu (okno kolem dneška) | benchmark B1, K7 |
| změna u Googlu v proudu změn do 500 ms od oznámení (proti falešnému serveru) | benchmark B2, K7 |
| dotaz na rozsah p99 pod 10 ms u běžného tenanta | benchmark B3, K7 |
| `kill -9` v libovolném okamžiku bez ztráty a duplicit | crash testy, K7 |
| obnova ze zálohy projde v CI | test zálohy a obnovy, K1 a K7 |
| WAL omezený checkpointerem | test WAL v K1, benchmark B6 |
| živá kontrola proti testovacímu účtu Google včetně T8 | K8, spouští uživatel |

## 2. Workspace

Jeden Cargo workspace, `edition = "2024"`, licence MIT, toolchain stable připnutý v `rust-toolchain.toml`. Každý crate má jednu odpovědnost. Crate, který fáze 1 nepotřebuje, nevzniká.

| Crate | Odpovědnost | Závisí na (interně) |
| --- | --- | --- |
| `musubi-model` | typy a rozhraní bez I/O: identifikátory, druh `Event`, kanonická událost, surový objekt s validátorem, kurzor, stránka změn, žurnál, schopnosti, chyby; traity `Provider`, `PushSource`, `Codec`, `TenantStore`, `ControlStore` | — |
| `musubi-recurrence` | převzaté jádro `rrule` 0.14 a hrana nad `jiff`: `expand(series, window, limit)`; politika gap/fold, povinné okno, strop výskytů | — |
| `musubi-store-sqlite` | implementace `TenantStore` a `ControlStore` nad `rusqlite`: soubory, schéma a migrace, checkpointer, LRU otevřených tenantů, záloha a obnova | `musubi-model` |
| `musubi-google` | `Provider` a `PushSource` pro Google Calendar (transport, stránkování, watch kanály, obnova tokenu) a `Codec<Event>` pro JSON událostí | `musubi-model` |
| `musubi-engine` | aktor účtu, plánovač nad trvalou frontou úloh, příjem stránek, sloučení do entity, index výskytů, žurnál, sběrnice změn, pojistky mazání | `musubi-model`, `musubi-recurrence` |
| `musubi-syncd` | binárka: konfigurace, HTTP API (`axum`), SSE, příjem webhooků, průkazy volajících, OAuth tok, šifrování tokenů, příkazy `serve`, `backup`, `restore` | všechny výše |
| `musubi-testkit` | falešný server Google, skriptovaný `FakeProvider` (`Provider` a `PushSource` v paměti), harness pro `kill -9`, fixtures, generátor zátěže pro benchmarky; `publish = false`, jen dev-závislost a vlastní binárky | `musubi-model` |

Směr závislostí:

```
                       musubi-syncd (bin)
        ┌──────────────┬───────┴────────┬────────────────┐
        ▼              ▼                ▼                ▼
 musubi-engine   musubi-store-sqlite  musubi-google   (musubi-testkit: jen dev)
   │      │            │                │                │
   │      ▼            │                │                │
   │  musubi-recurrence│                │                │
   ▼                   ▼                ▼                ▼
 ──────────────────────── musubi-model ───────────────────────
```

Pravidla:

- `musubi-model` nezávisí na žádném crate projektu a nedělá I/O.
- Všechny crates mají `publish = false`: fáze 1 nic na crates.io nevydává. Crate, který se vydávat bude, změní příznak ve vlastním PR.
- Engine nezná SQLite ani Google. Pracuje proti traitům. V testech dostane `musubi-store-sqlite` nad dočasným adresářem a `FakeProvider` z `musubi-testkit`: skriptované stránky, chyby (`CursorExpired`, `ReauthRequired`, `RateLimited`) a oznámení, s počítadlem volání. Obojí jsou dev-závislosti. `musubi-google` engine nepoužívá ani v testech; cestu engine + adaptér + falešný server Google testuje `musubi-syncd` v K6 a K7. Proto K5 nezávisí na K4.
- Adaptér nezná engine ani úložiště.
- `musubi-store-sqlite` a `musubi-google` smí přímo použít jen `musubi-syncd` (a testy). Dev-závislosti pro testy jsou povolené. CI to hlídá testem `crates/musubi-testkit/tests/dependency_direction.rs`, který běží v `cargo test --workspace`: přečte `cargo metadata` a porovná interní závislosti každého crate s tabulkou povolených (tabulka výše); dev-závislosti povoluje kromě `musubi-engine` → `musubi-google`. Nový crate, který v tabulce chybí, test také zastaví. Test kontroluje jen přímé hrany. Pro běžné závislosti to stačí, protože tabulka je uzavřená (co smí crate použít, používá jen to, co smí i on); u dev-závislostí by cesta přes jiný crate prošla, proto se kontrolují při revizi. Pravidla a postup změny jsou v `CONTRIBUTING.md`.
- Proč ne `cargo-deny` (ověřeno v K0 s cargo-deny 0.20): `[[bans.deny]]` s `wrappers` nerozliší dev-závislosti, takže zakáže i povolené `musubi-engine` → `musubi-store-sqlite` v `[dev-dependencies]`. Volba `[graph] exclude-dev = true` je globální: pustí i zakázané `musubi-engine` → `musubi-google` v testech a vyřadí dev-závislosti i z kontroly licencí a advisories.

Co záměrně nevzniká:

- `musubi-ical` (calcard a vrstva záplat): Google posílá JSON, iCalendar přijde s CalDAV ve fázi 2.
- Samostatný crate pro API, ověřování nebo šifrování: jsou to moduly `musubi-syncd`, dokud je nepotřebuje druhá binárka.
- Backend PostgreSQL: později, za stejným traitem.

Hlavní externí závislosti podle kapitoly 8 návrhu: `tokio`, `reqwest` (rustls), `axum`, `tower-http`, `serde`, `serde_json`, `jiff` (jen přibalená tzdb: `default-features = false`, `tzdb-bundle-always`, bez `tzdb-zoneinfo` a `tz-system`, aby rozbalení opakování dalo na každém stroji stejný výsledek), `rusqlite` (bundled), `ring` (Ed25519, AES-256-GCM, SHA-256; K6 ho používá přímo místo `oauth2`, `jsonwebtoken` a `aes-gcm`, PKCE je pár řádků v `musubi-syncd`), `secrecy`, `zeroize`, `tracing`, `governor`, v testech `proptest` a `insta`. Nic dalšího bez důvodu v PR.

## 3. Úložiště

### 3.1 Soubory

```
<data>/control.db                         řídicí rovina (jedna na instanci)
<data>/tenants/<tenant_id>/main.db        hlavní soubor tenanta (+ -wal, -shm)
<data>/tenants/<tenant_id>/outbox.db      soubor outboxu; vzniká ve fázi 3
<data>/backups/<čas>/…                    snímky
```

- `tenant_id` je náhodný 128bitový identifikátor; textově 26 znaků malé base32hex (RFC 4648, bez paddingu), stejně jako všechny naše identifikátory (`musubi-model::id`). Base32hex proto, že je to zároveň platné klientské ID události u Googlu a řazení textu odpovídá řazení čísel. Do cesty nikdy nejde vstup od volajícího.
- `control.db`: tenanti, klíče API (jen hash), účty a šifrované tokeny, trvalá fronta úloh, watch kanály (id kanálu → tenant, účet, kolekce, tajný token kanálu). Zápisy `synchronous=FULL`, jedinou výjimkou je pronájem úloh (`lease_due`) s `NORMAL`: je to jediný fsync s `FULL` na cestě od push notifikace k syncu po koalescenčním okně (zařazení úlohy webhookem je také `FULL`, ale leží uvnitř 150 ms okna, které B5 odečítá; B5 kvůli pronájmu na CI čekalo až 160 ms) a pronájem ztracený výpadkem napájení je totéž co vypršelý, protože jeho držitel zemřel s ním a úloha prostě běží znovu. Přežije pád procesu a synchronizuje ho nejbližší zápis s `FULL`.
- `main.db`: tabulky podle spiku ([storage.md](../research/phase0/storage.md), 3.1): `raw`, `items`, `entities`, `placements`, `occurrences`, `changes`, k tomu `collections` (kurzor, pokrytí, stav) a `meta` (verze schématu; vodoznak `projected` je rezervovaný pro fázi 3). Pět indexů podle kapitoly 5.6 návrhu. Žádné `WITHOUT ROWID` u tabulek s těly. Doplněno v K1: výskyty delší než 7 dní mají vlastní částečný index `occurrences_long` podle konce, takže jedna dlouhá událost nerozšíří časový sken každého dotazu `range`.
- `outbox.db`: mutace, doručení, odchozí zprávy. Ve fázi 1 nevzniká, protože fáze 1 nemá mutace. Jméno, umístění v adresáři tenanta a pořadí v záloze jsou ale dané už teď a test zálohy s ním počítá.

### 3.2 Podmínky z fáze 0 a kdy se plní

Podmínky z kapitoly 4.3 návrhu jsou požadavky. Fáze 1 plní všechny, které se týkají čtecí cesty. Zbytek se plní ve fázi 3, před první mutací, a rozhraní je na to připravené.

| Podmínka | Fáze 1 | Fáze 3 |
| --- | --- | --- |
| build s `SQLITE_DEFAULT_MEMSTATUS=0` a `HAVE_FDATASYNC` (`LIBSQLITE3_FLAGS` v `.cargo/config.toml`) | ano | — |
| `busy_timeout` jako první pragma, zápisy `BEGIN IMMEDIATE`, čtecí a zapisovací spojení zvlášť | ano | — |
| jeden zapisovatel na soubor | ano (zapisovatel tenanta pro `main.db`) | jediný zapisovatel outboxu pro `outbox.db`: přijetí, doručení z promítnutí, výsledky doručení |
| vlastní checkpointer: `PASSIVE` na pozadí jen pro WAL s commitem, který ještě není v `main.db` (od 8 MB po 50 ms, od 64 MB po 1 s, menší 10 minut od prvního takového commitu, u WAL z minulého běhu od prvního otevření tenanta; doba, kdy je tenant zavřený, se počítá, WAL po lhůtě přesune nejbližší otevření; bez takového WAL vlákno spí, dokud ho nevzbudí commit nebo otevření tenanta), `TRUNCATE` v zapisovači po stránce nad prahem 64 MB, čekání na čtenáře nejvýš 10 ms, back-off 1 s nebo +32 MB; `journal_size_limit`, vysoký `wal_autocheckpoint` (jen soubory tenantů; `control.db` nemá checkpointer a drží výchozí hodnotu). Doplněno v K1: čtení i `PASSIVE` na pozadí procházejí branou v procesu, kterou `TRUNCATE` na ty 10 ms uzavře a vyprázdní (po vyprázdnění pustí čtení dál, jen `PASSIVE` čeká do konce resetu), a zapisovatel před `TRUNCATE` sám pustí `PASSIVE`. Bez toho se překrývající čtenáři střídají na starých značkách čtení, WAL se nikdy nevyprázdní a import rostl přes 256 MB; `TRUNCATE` navíc nemá na zámku checkpointu busy handler, takže souběžný `PASSIVE` ho shodí hned | ano | přijetí reset nikdy nevolá |
| omezená délka čtecích transakcí; dlouhá čtení přes backup API nebo `VACUUM INTO` | ano: rozsah je stránkovaný, export a záloha jdou přes backup API | — |
| id se nikdy znovu nepoužijí | `changes.seq` je `AUTOINCREMENT` | id mutací `AUTOINCREMENT` |
| stránka příjmu jedna transakce `synchronous=NORMAL` | ano | — |
| metriky: největší WAL, délka `TRUNCATE`, počet neúspěšných resetů na tenanta | ano | i pro `outbox.db` |
| outbox v samostatném souboru jako zdroj pravdy, promítnutí s vodoznakem, žádná atomicita přes soubory, kontrola výchozí revize včetně nepromítnutých mutací; doručení z promítnutí commitnutá v `outbox.db` dřív než vodoznak v `main.db`; replay jako první po otevření tenanta a doručení, která už v outboxu jsou, mají přednost před novým výpočtem (návrh, kapitola 3.5) | jen rozhraní a rozvržení souborů | ano |
| záloha: nejdřív `main.db`, potom `outbox.db` | pořadí v kódu zálohy | ano |

### 3.3 Rozhraní úložiště

Úzké rozhraní, proti kterému se píše engine. Logika slučování ani plánování v něm není: jediný zapisovatel tenanta si stav přečte, rozhodne a zapíše výsledek jednou operací. Ve fázi 1 má `TenantStore` 19 operací (5–23) a továrna `Storage` 4, ve fázi 3 přibude 6.

Náčrt (signatury, ne implementace):

```rust
/// Továrna a životní cyklus. Implementuje `musubi-store-sqlite`, později PostgreSQL.
pub trait Storage: Send + Sync {
    type Tenant: TenantStore + 'static;
    fn open(&self, t: TenantId) -> Result<Self::Tenant, StoreError>;         // 1  líná migrace, LRU
    fn create_tenant(&self, t: TenantId) -> Result<(), StoreError>;          // 2
    fn delete_tenant(&self, t: TenantId) -> Result<(), StoreError>;          // 3  smaže všechny soubory
    fn backup(&self, t: TenantId, dest: &Path) -> Result<BackupInfo, StoreError>; // 4  main, potom outbox
}

pub trait TenantStore: Send {
    // Čtení: souběžná, krátké čtecí transakce, výsledky stránkované.
    fn head(&self) -> Result<Seq, StoreError>;                                       // 5
    fn collections(&self) -> Result<Vec<CollectionState>, StoreError>;               // 6
    fn entity(&self, id: EntityId, inc: Include) -> Result<Option<EntityView>, StoreError>; // 7
    fn item(&self, id: ItemId, inc: Include) -> Result<Option<ItemView>, StoreError>;       // 8  i surový obsah
    fn items_by_remote(&self, col: CollectionId, keys: &[RemoteKey])
        -> Result<Vec<ItemState>, StoreError>;                                       // 9  validátor, hash, entita
    fn range(&self, q: &RangeQuery) -> Result<RangePage, StoreError>;                // 10 stránka, varianta jen s id
    fn changes(&self, since: Seq, limit: u32) -> Result<ChangesPage, StoreError>;    // 11 `CursorTooOld` po prořezu
    fn unseen_count(&self, col: CollectionId, read: ReadId) -> Result<u64, StoreError>; // 12 pro pojistku mazání
    fn unseen(&self, col: CollectionId, read: ReadId, after: Option<&RemoteKey>, limit: u32)
        -> Result<Vec<RemoteKey>, StoreError>;                                       // 13 klíče pro pojistku, keyset
    fn series_to_extend(&self, until: Timestamp, limit: u32)
        -> Result<Vec<SeriesRef>, StoreError>;                                       // 14 posun horizontu indexu
    fn stats(&self) -> Result<StoreStats, StoreError>;                               // 15 WAL, TRUNCATE, velikosti

    // Zápis: volá jen zapisovatel tenanta, každá operace je jedna transakce.
    fn apply_discovery(&mut self, d: &DiscoveryWrite) -> Result<(), StoreError>;     // 16
    fn apply_page(&mut self, p: &PageWrite) -> Result<Seq, StoreError>;              // 17 položky, raw, entity,
                                                                                     //    umístění, výskyty,
                                                                                     //    žurnál, kurzor
    fn finish_full_read(&mut self, col: CollectionId, read: ReadId)
        -> Result<Seq, StoreError>;                                                  // 18 náhrobky nepřítomných
    fn purge_collection(&mut self, col: CollectionId) -> Result<Seq, StoreError>;   // 19 zaniklá kolekce, odpojení
    fn set_collection_state(&mut self, col: CollectionId, s: &CollectionStatus)
        -> Result<(), StoreError>;                                                   // 20 stav, chyba, pokrytí
    fn extend_occurrences(&mut self, w: &OccurrenceWrite) -> Result<(), StoreError>; // 21
    fn prune_clock(&mut self, now: Timestamp, older_than: Timestamp)
        -> Result<PruneClock, StoreError>;                                           // 22 pojistka hodin: podezřelý skok vynechá jeden běh
    fn prune(&mut self, older_than: Timestamp, step: PruneStep)
        -> Result<PruneInfo, StoreError>;                                            // 22 jeden omezený krok; osiřelá raw bez ohledu na stáří

    // Fáze 3 (soubor outboxu), zde jen pro tvar:
    // fn accept(&self, m: &MutationWrite) -> Result<Accepted, AcceptError>;        // outbox.db, FULL
    // fn unprojected(&self, after: MutationId, limit: u32) -> …;
    // fn insert_deliveries(&self, d: &[DeliveryWrite]) -> …;                       // outbox.db, před `project`;
    //     insert-or-ignore podle (mutace, umístění): nikdy nezmění stav existujícího doručení
    // fn project(&mut self, batch: &ProjectionWrite) -> …;                         // main.db + vodoznak
    // fn due_deliveries(&self, limit: u32) -> …;
    // fn record_outcome(&self, d: DeliveryId, o: &DeliveryOutcome) -> …;           // outbox.db, FULL; i `Sent` před
    //     odesláním: „odesláno" bez výsledku je po restartu nejisté (pozorování, ne nové odeslání)
}
```

Závazné signatury, typy a jejich kontrakty jsou od K0 v `crates/musubi-model/src/store.rs` a `control.rs`; náčrt výše je jejich zkratka. Upřesnění z K0 proti původnímu náčrtu:

- `ReadId` přiděluje engine, musí být větší než `CollectionState::last_read` (o jedna víc je vždy platné). `CollectionState::active_read` drží rozběhnuté úplné čtení, aby první čtení kolekce po pádu pokračovalo se stejným `ReadId`; pozdější čtení po pádu začne znovu s novým. Stránka s `read: Some(r)` čtení `r` zahájí; je-li aktivní starší čtení, nahradí ho a jeho značky „viděno" zahodí (nové úplné čtení po `CursorExpired`). Starší `r` nebo `r` nepřevyšující `last_read` je `StoreError::StaleRead` a nic se nezapíše.
- Dokud je čtení aktivní, každá stránka kolekce označí klíče svých `upserts`, `unchanged` i `removals` jako viděné, ať má `read` jakýkoli. Delta stránky zapsané mezi poslední stránkou čtení a `finish_full_read` (pád, dokončení pozdržené pojistkou mazání) se tak počítají a jejich položky se nesmažou.
- `PageWrite::last` označí poslední stránku: na stránce aktivního čtení nastaví `CollectionState::read_complete`. `finish_full_read` projde jen pro aktivní čtení s `read_complete`, jinak vrátí `StaleRead`; po restartu tak engine z `read_complete` pozná, zda čtení ještě běží, nebo zbývá jen dokončit.
- `PageWrite` nese kromě `upserts` a `removals` i seznam `unchanged`: klíče, které přišly se stejným validátorem nebo hashem surového obsahu. Nic se pro ně nezapíše, jen se označí jako viděné (jinak by je `finish_full_read` smazal).
- Pojistka hromadného mazání: `unseen_count` řekne, kolik položek by `finish_full_read` smazal, `unseen` vrátí jejich klíče po stránkách (keyset podle klíče). Engine je ověří přes `Provider::fetch`; objekty, které stále existují, znovu označí jako viděné přes `apply_page` s `read: Some(r)`, `cursor: None` a klíči v `unchanged` (nebo v `upserts`, pokud se změnily). Zbytek smaže `finish_full_read`.
- Delta hlásí jen to, co poskytovatel ohlásit chce: Google vyřazuje staré roky ze svých kalendářů svátků, aniž by to v deltě bylo. Kolekce čtená deltou se proto jednou za `Config::full_read_every` (den) přečte celá v pruhu na pozadí, v čase daném jejím id, aby se kolekce uzlu rozložily po celém dni (`musubi-engine/src/whole.rs`). Po úplném čtení engine ověří přes `Provider::fetch` každou chybějící položku, bez ohledu na práh pojistky; práh platí už jen pro deltu, ze které se stal úplný výpis. Úplné čtení, které se nedaří dokončit, delty nezastaví: uložený kurzor zůstává kurzorem delty až do poslední stránky čtení, pozici uvnitř čtení drží jen paměť a čtení začne znovu, jakmile delta mezitím přinesla změnu. Když přímé čtení skončí chybou (`Permanent` nebo `Transient`), engine přečte ještě jednou samotnou kolekci: neodpoví-li, je to chyba kolekce a stránka počká celá; odpoví-li, čte objekty po jednom a ty, které selžou samy, nechá tak, jak jsou uložené (`musubi-engine/src/withheld.rs`). Na takový objekt se ptá znovu (po `Transient` od minuty do hodiny, po `Permanent` za den a při každém úplném čtení) a kolekce do té doby hlásí chybu s jejich počtem.
- `finish_full_read` označí nepřítomnou položku za smazanou i s entitou. To platí jen ve fázi 1, kde má entita jedno umístění. Ve fázích 3 a 4 s více umístěními nepřítomnost položky jen odpojí dané umístění a entita zůstane (návrh 12.7); operace se tehdy změní.
- `purge_collection` odstraní kolekci, kterou engine přestal synchronizovat (zmizela z úplného objevení a je to potvrzené, nebo se odpojuje její účet): náhrobky všech položek s entitami a výskyty, záznamy v žurnálu, smazání kolekce. Její `CollectionId` se znovu nepoužije. Tím má `CollectionState::gone` operaci, která ho ukončí.
- `CollectionStatus` nese i `synced_at` (konec posledního úspěšného čtení jakéhokoli průchodu, návrh 3.1; delta ho zapíše v commitu své poslední stránky přes `PageWrite::synced_at`, a když nic nepřinesla, drží ho jen engine v paměti, takže po restartu může být starší, nikdy novější než čtení) a `full_read_at` (konec posledního dokončeného úplného čtení) pro stav v API.
- Hash surového obsahu je SHA-256 (`Raw::hash`, typ `RawHash`).
- Každá položka nese `schema_version` kanonického tvaru (`Kind::SCHEMA_VERSION`) a `mapping_version` kodeku; `ItemState` vrací obojí, takže zapisovatel pozná položku dekódovanou starším tvarem. Operace, která takové položky vyjmenuje pro nové dekódování ze surové vrstvy, ve fázi 1 není: `Event::SCHEMA_VERSION` je 1 a nic se nepřevádí. Přidá ji první změna kanonického tvaru (nejpozději fáze 2).
- Výjimky série u Googlu jsou ve fázi 1 samostatné položky a entity. Spojuje je `Correlation { uid, recurrence_id }`: výskyt hlavní série nahrazený výjimkou se z `range` vynechá. `recurrence_id` je `Timestamp` (stejně v `OccurrenceRow`, `RangeCursor` a `OccurrenceView`): u výskytu v zóně skutečný okamžik; u plovoucího a celodenního výskytu místní datum a čas zapsaný, jako by byl v UTC. Obě strany korelace tak porovnávají stejná čísla bez zóny.
- Pravidla opakování jsou v kanonickém tvaru textem RRULE; rozbalení dělá engine přes `musubi-recurrence` a výsledek zapíše jako `Occurrences` (řádky plus `SeriesSpan` s `indexed_until`).
- `RangePage::unindexed` (jen na první stránce) vrací série, jejichž index končí dřív než okno dotazu; volající je pro tento dotaz rozbalí sám přes `musubi-recurrence`. Index posouvá `series_to_extend` a `extend_occurrences`.

Obnova (`restore`) je offline příkaz `musubi-syncd restore`, ne operace traitu: nesmí běžet nad otevřeným tenantem.

`ControlStore` je samostatný trait nad `control.db` (25 operací, synchronní, `&self`):

- tenanti: vložit, smazat;
- klíče API: vložit hash, najít podle hashe, zneplatnit;
- účty: vložit nebo nahradit, najít podle id, najít podle (tenant, poskytovatel, `subject`), vypsat účty tenanta, změnit stav, smazat. Trojice (tenant, poskytovatel, `subject`) je unikátní: stejná trojice pod jiným id je `AlreadyExists`, takže nové připojení téhož účtu Google zachová jeho id. Odpojení (`AccountState::Removing`): engine odhlásí kanály účtu, každou jeho kolekci odstraní přes `purge_collection` a nakonec zavolá `delete_account`, které smaže účet s tokeny, úlohami a kanály; po restartu kroky pokračují. Úloha nese účet v indexovaném sloupci `account` (může být prázdný), odvozeném z druhu úlohy; `ExtendIndex` a `Maintain` patří tenantovi a smaže je jen `delete_tenant`;
- šifrované tokeny: zapsat, přečíst (zapečetěný blob);
- rozběhnuté přihlášení OAuth: `put_oauth_state` uloží záznam pod SHA-256 parametru `state` (tenant, poskytovatel, případně účet k novému připojení, ověřovač PKCE, platnost) a smaže prošlé; `take_oauth_state` ho v jedné transakci vrátí a smaže, takže `state` platí jednou. Stav tedy není podepsaný a bezstavový: jednorázovost z K6 vyžaduje záznam;
- fronta úloh: zařadit se sloučením duplicit podle klíče `dedup` v rámci tenanta a jen mezi nepronajatými úlohami (běžící úloha se nesloučí, aby nepřišla o nový podnět), kdy platí dřívější `due`; pronajmout splatné na dobu `lease_for`; prodloužit pronájem (`extend_lease`, dlouhé úplné čtení); dokončit; přeplánovat s volbou `count_attempt` (chyba s odkladem počítá pokus, omezení rychlosti ani plánované pokračování ne). Prodloužení, dokončení i přeplánování jen s platným `LeaseId`, jinak `LeaseLost`. Úloha s pokračováním (další část úplného čtení) zařadí pokračování před `complete`: pád mezi tím nechá starou úlohu znovu běžet (stránky jsou idempotentní), nikdy nezůstane žádná;
- watch kanály: zapsat, najít podle id kanálu, vypsat kanály tenanta nebo jednoho jeho účtu (před `delete_account` a `delete_tenant`), smazat, vypsat ty, kterým brzy vyprší platnost. `ChannelRecord` je `{ tenant, account, collection: CollectionId, sub: Subscription }`, klíčem je `sub.channel` (samostatné `id` by ho jen opakovalo). Token kanálu je v `Subscription` jako `SecretString`, ne prostý `String`. Webhook tak oznámení ověří přes `PushSource::verify` bez otevření úložiště tenanta. V `control.db` je token kanálu uložený nešifrovaně: není to přihlašovací údaj, podvržené oznámení umí jen spustit synchronizaci kolekce kanálu, která čte poskytovatele tokeny účtu, a `verify` potřebuje prostou hodnotu u každého oznámení bez cesty přes trezor. K6 rozhodnutí znovu posoudil a ponechal: konkrétní útok nenašel. Podvržené oznámení nezíská data ani tokeny, nanejvýš zařadí synchronizaci, kterou fronta sloučí (`dedup`); token se porovnává v konstantním čase; kdo čte `control.db`, má i zapečetěné tokeny účtů, hashe klíčů a fronty, takže šifrování tokenu kanálu by ochranu nezvýšilo.

`TokenVault` je pohled enginu na tokeny účtu: `load(account) -> Option<AccountTokens>` a `store(account, &AccountTokens)`, prosté tokeny (`refresh`, `access` jako `SecretString`, `access_until`). Implementuje ho `musubi-syncd` nad `write_tokens`/`read_tokens` se šifrováním AES-GCM vázaným na tenanta a účet; model ani engine šifrování neznají. Když `Provider::refresh` vrátí nový (rotovaný) refresh token, engine ho nejdřív trvale uloží přes `store` a nový access token použije až po `Ok` (návrh 7): starý refresh token už neplatí, ztráta nového by vynutila nové přihlášení.

Invarianty, které hlídají kontraktní testy traitu (běží proti každé implementaci):

- stránka je celá i s kurzorem, nebo není vůbec;
- opakovaná stránka se stejnými validátory nezmění položky, entity ani žurnál a neposune `seq`; jen zaznamená, že ji úplné čtení vidělo; mimo úplné čtení a se stejným kurzorem nezapíše nic (žádná stránka ve WAL);
- commit přepíše jen stránky tabulek a indexů, jejichž hodnoty se mění: přejmenování nesahá na výskyty ani na indexy položek a entit; přesný seznam pro každý druh commitu hlídá test `musubi-syncd/tests/pages.rs`;
- `seq` roste a nikdy se znovu nepoužije, ani po prořezu a pádu;
- dokud je úplné čtení `r` aktivní, každá stránka kolekce (i delta stránka po jeho poslední stránce) označí své klíče jako viděné čtením `r`; `finish_full_read(col, r)` projde jen po stránce `r` s `last` a označí jako smazané jen živé položky, které `r` nevidělo;
- jedna položka na (kolekce, vzdálený klíč), jedna entita na položku (ve fázi 1);
- `range` vrací výskyty seřazené, stránkované a bez duplicit přes hranici stránky.

## 4. Kontrakt adaptéru ve fázi 1

Kapitola 6 návrhu, zúžená na čtení. Rozdělení na čtecí a zapisovací trait dovolí přidat zápis ve fázi 3 bez změny čtecí části a bez metod, které by ve fázi 1 jen panikařily.

```rust
#[async_trait]
pub trait Provider: Send + Sync {
    fn descriptor(&self) -> ProviderDescriptor;            // včetně úplných schopností (6.2)
    async fn discover(&self, cx: &AccountCx) -> Result<Discovery, SyncError>;
    fn changes<'a>(&'a self, cx: &'a AccountCx, col: &'a CollectionRef,
                   cursor: Option<Cursor>, hint: FetchHint)
        -> BoxStream<'a, Result<ChangePage, SyncError>>;
    async fn fetch(&self, cx: &AccountCx, refs: &[RemoteRef])
        -> Result<Vec<RemoteObject>, SyncError>;
    async fn refresh(&self, refresh_token: &SecretString) -> Result<AccessToken, SyncError>;
    fn push(&self) -> Option<&dyn PushSource> { None }
}

#[async_trait]
pub trait PushSource: Send + Sync {
    async fn subscribe(&self, cx: &AccountCx, col: &CollectionRef, callback: &http::Uri)
        -> Result<Subscription, SyncError>;              // nese skutečnou `expiration`
    async fn unsubscribe(&self, cx: &AccountCx, s: &Subscription) -> Result<(), SyncError>;
    fn channel_of(&self, headers: &HeaderMap) -> Option<ChannelId>;
    fn verify(&self, headers: &HeaderMap, known: &Subscription) -> Result<PushHint, PushRejected>;
}

pub trait Codec<K: Kind> {
    const MAPPING_VERSION: u32;
    fn decode(raw: &Raw) -> Decoded<K::Canonical>;      // čistá funkce, bez I/O
}

// Fáze 3: `ProviderWrite: Provider` s `apply` a `locate`; `Codec` dostane `encode`.
// Fáze 4: `project` a `lift`.
```

Závazné signatury jsou od K0 v `crates/musubi-model/src/provider.rs`. Upřesnění z K0 proti původnímu náčrtu:

- `refresh` je nová metoda: výměna refresh tokenu za přístupový u token endpointu poskytovatele. Volá ji engine, nejvýš jednou na účet najednou; adaptér sám tokeny neobnovuje.
- `channel_of` je nová metoda: webhook potřebuje z hlaviček zjistit id kanálu, aby našel `Subscription` v `ControlStore`, a teprve potom volá `verify`.
- Callback je `http::Uri` (crate `http`, který používá `reqwest` i `axum`), ne `Url`.
- `discover` vrací `Ok` jen s úplným seznamem; při selhání uprostřed vrátí `SyncError::PartialDiscovery { found, .. }` a engine nic nesmaže.
- `ChangePage` má tvar `{ pass, upserts, removals, cursor: Option<Cursor>, last }`. `pass` je `Window`, `Full` nebo `Delta`. Kurzor je na každé stránce úplného čtení i delty (poslední nese kurzor pro příští delta), u okna je `None`: okno se opakuje, nepokračuje. `FetchHint { start: Start::Full | Start::Window(okno), page_size }` určuje, jaké čtení začít, když kurzor chybí.
- `Decoded` je `Canonical(T)` nebo `Unsupported { reason }`: objekt bez kanonického tvaru se uloží jen surově, není to chyba čtení. `Codec` nemá `self`, takže není object-safe; engine ho dostává jako typový parametr.

Co už ve fázi 1 drží tvar pro zápis:

- `RemoteObject` nese surový obsah beze změny a validátor (u Googlu `etag`). To je základ podmíněného zápisu.
- `Decoded` zachová neznámá pole v surové vrstvě; kanonický tvar je jen pohled.
- `ProviderDescriptor` hlásí všechny schopnosti z kapitoly 6.2 včetně `conditional_update`, `conditional_delete` a vytvoření s klientským ID (Google: base32hex, 5–1024 znaků). API je vystaví hned.
- Identifikátory umístění jsou naše, vzdálený klíč je zvlášť. Předem přidělené vzdálené ID ve fázi 3 tak nic nemění.
- `AccountCx` dává adaptéru id účtu, přístupový token, omezovač a hodiny. HTTP klienta v něm není: je to pole adaptéru (sdílený klient na poskytovatele), aby `musubi-model` nezávisel na `reqwest`. Obnovu tokenu dělá engine přes `Provider::refresh` jednou na účet najednou; `invalid_grant` je `SyncError::ReauthRequired`.

Chyby jsou typované podle toho, co má engine udělat: `ReauthRequired`, `Unauthorized` (odmítnutý přístupový token: engine zavolá `refresh` a zkusí to jednou znovu), `RateLimited { retry_after }`, `CursorExpired`, `Transient`, `Permanent`, `PartialDiscovery`.

Google ve fázi 1 (fakta z [providers.md](../research/phase0/providers.md)):

- stránka nejvýš 2500; prázdná stránka s `nextPageToken` neznamená konec;
- `410 Gone` u sync tokenu je `CursorExpired`, následuje úplné čtení;
- první dojem: dotaz s `timeMin`/`timeMax` kolem dneška bez tokenu, potom úplné čtení, které vrátí `nextSyncToken`;
- série: hlavní událost s `recurrence` a výjimky jako samostatné události s `recurringEventId`; rozbalení dělá náš `musubi-recurrence`, ne Google;
- watch kanál: obnova podle vrácené `expiration` (výchozí 604 800 s), ne podle předpokladu; oznámení jen označí kolekci jako špinavou;
- `429` a `403 rateLimitExceeded` s `Retry-After` jdou do omezovače.

## 5. Kontrolní body

Pořadí je závazné jen tam, kde to říkají závislosti. K0 je brána: dokud neprojde, nic dalšího nezačne.

```
K0 ─┬─ K1 úložiště ──┬─ K5 engine ──────────────────┐
    ├─ K2 rekurence ─┘                              │
    │  K1 ─ K6 server (spojení s K4 a K5) ──────────┼─ K7 důkaz ─ K8 živá kontrola
    ├─ K3 falešný Google ─┐                         │
    └─ K4 adaptér Google ─┴─ testy transportu ──────┘
```

### K0. Kostra a rozhraní

- **Cíl:** zafixovat rozhraní, aby K1–K4 mohly běžet souběžně bez dohadování.
- **Crates:** všech sedm. `musubi-model` úplně (typy a traity z kapitol 3 a 4 tohoto plánu); ostatní jen prázdná kostra, která se přeloží.
- **Dále:** `rust-toolchain.toml`, `.cargo/config.toml` s `LIBSQLITE3_FLAGS`, `deny.toml`, workflow CI (kapitola 7), `CONTRIBUTING.md` s pravidly směru závislostí.
- **Přijetí:**
  - CI je zelené na prázdném workspace: fmt, clippy `-D warnings`, test, `cargo deny check`;
  - porušení směru závislostí (třeba `musubi-engine` → `musubi-store-sqlite` v `[dependencies]`) CI zastaví (job test, kapitola 2);
  - `cargo deny check` projde jen s dokumentovanými výjimkami (v K0 RUSTSEC-2023-0071 s důvodem a datem revize; K6 ji odstranil, protože `jsonwebtoken` ani `rsa` ve stromu nejsou);
  - kostra `FakeProvider` v `musubi-testkit` implementuje `Provider` a `PushSource` v paměti a projde typový test stránkování: rozhraní jde implementovat bez `unsafe` a bez `todo!()`. Skriptování dodělá K5.
- **Závisí na:** nic.
- **Souběžně:** nic; je to brána.

### K1. Úložiště SQLite

- **Cíl:** `TenantStore`, `ControlStore` a `Storage` podle kapitoly 3, se všemi podmínkami pro fázi 1.
- **Crates:** `musubi-store-sqlite`.
- **Přijetí:**
  - kontraktní testy invariantů z kapitoly 3.3 procházejí;
  - `kill -9` podprocesu uprostřed smyčky `apply_page` (200 opakování v CI): po znovuotevření je kurzor kolekce shodný s poslední celou stránkou a žádná položka není zdvojená;
  - syntetický import 50 000 událostí se souběžnými čtenáři: největší WAL nepřekročí 256 MB a `stats()` hlásí délky `TRUNCATE` a neúspěšné resety; v release buildu (CI ho tak pouští) proběhne aspoň jeden `TRUNCATE`, neúspěšných resetů není víc než úspěšných a nejdelší čekání čtení na bránu je do 50 ms bez ohledu na rychlost fsync (`SqliteTenant::gate_wait_max`, protože `StoreStats` je typ modelu);
  - záloha za běhu zápisu přes backup API, obnova do nového adresáře: `range` a `changes` vrací totéž co zdroj k okamžiku zálohy;
  - líná migrace při otevření: tenant se starší verzí schématu se otevře a migruje, novější verzi odmítne;
  - LRU zavře nejdéle nepoužitý soubor a znovuotevření je pod 1 ms (měří se, nehlídá). Tenanta, kterého 20 minut nikdo neotevřel, zavře checkpointer, ať je otevřených kolik chce: jeho spojení drží asi 1 MB haldy. Doba je delší než nejdelší běžný interval dotazu (15 minut ± 10 %) a kratší než interval spícího účtu a účtu s push kanálem (hodina): dotaz, který tenanta musí znovu otevřít, stojí čtyři synchronizace místo tří a přepsání obou souborů `-shm`.
- **Závisí na:** K0.
- **Souběžně:** K2, K3, K4.

### K2. Rekurence

- **Cíl:** `musubi-recurrence` podle verdiktu [recurrence.md](../research/phase0/recurrence.md): převzaté jádro `rrule` 0.14, hrana nad `jiff`, povinných 12 úprav kromě těch, které se týkají vlastní VTIMEZONE (bod 8 jen pro IANA zóny; zbytek s CalDAV ve fázi 2).
- **Crates:** `musubi-recurrence`.
- **Přijetí:**
  - korpus ze spiku jako fixtures v `tests/differential`: 0 rozdílů proti uloženým očekáváním (dateutil a calcard-next se pouští jen při regeneraci, ne v CI);
  - regresní případy: `dst-prague-explicit-gap-dtstart`, `until-before-dtstart`, `rdate-only`, `dtstart-not-in-rule`, `floating-daily-host-gap` (plovoucí čas nikdy v zóně hostitele);
  - bez okna to nejde zavolat (typově), strop výskytů vrací chybu, ne useknutý výsledek;
  - `proptest`: výskyty jsou seřazené, v okně, bez duplicit, nejvýš strop;
  - fuzz harness převzatý z `rrule-afl-fuzz` běží v nočním CI (upstream harness ověřen 11. 11. 2026: s `cargo-afl` 0.18.2 funguje);
  - licence převzatého kódu (`LICENSE-MIT`, `LICENSE-APACHE`, copyright) jsou v adresáři vendored kódu.
- **Závisí na:** K0.
- **Souběžně:** K1, K3, K4.

### K3. Falešný server Google

- **Cíl:** hermetický server, proti kterému běží testy adaptéru, enginu, crash testy i benchmarky. Žádný test v CI nesahá na síť.
- **Crates:** `musubi-testkit`.
- **Umí:** `calendarList`, `events.list` s `pageToken`, `syncToken`, `timeMin`/`timeMax`, `showDeleted`, `maxResults` do 2500; prázdnou stránku s `nextPageToken`; `410` na prošlý token; `events.watch` a `channels.stop` s doručením oznámení na callback včetně hlaviček kanálu; token endpoint OAuth s obnovou a `invalid_grant`; `429` s `Retry-After`; nastavitelnou odezvu a velikost stránky; skriptované změny („za 2 s změň událost X a pošli oznámení").
- **Přijetí:**
  - vlastní testy serveru: tvar odpovědí odpovídá polím z dokumentace a fixtures se zaznamenanými odpověďmi z K8 (doplněno v K8b: `crates/musubi-google/tests/fixtures/live/`, fake vrací `dateTime` v offsetu kalendáře jako Google);
  - stav serveru je deterministický ze seedu, takže crash test umí porovnat výsledek s pravdou;
  - každá odchylka od dokumentace je v souboru `FIDELITY.md` testkitu.
- **Závisí na:** K0.
- **Souběžně:** K1, K2, K4.

### K4. Adaptér Google

- **Cíl:** `Provider`, `PushSource` a `Codec<Event>` pro Google Calendar.
- **Crates:** `musubi-google`.
- **Přijetí:**
  - zlaté fixtures kodeku (`insta`): událost s časem, celodenní, série s výjimkou, zrušený výskyt, událost se zónou mimo zónu kalendáře, neznámé pole; neznámé pole zůstane v surové vrstvě beze změny;
  - `decode` nedělá I/O a nepanikaří na žádném vstupu (`proptest` nad náhodným JSON);
  - proti K3: úvodní okno, úplné čtení se stránkováním přes prázdnou stránku, inkrement, `410` → `CursorExpired`, `429` respektuje `Retry-After`, `invalid_grant` → `ReauthRequired`;
  - watch: založení, obnova podle vrácené `expiration`, zrušení; `verify` odmítne oznámení s cizím tokenem kanálu.
- **Závisí na:** K0; testy transportu na K3 (kodek a fixtures mohou začít hned).
- **Souběžně:** K1, K2, K3.

### K5. Engine

- **Cíl:** čtecí cesta z kapitoly 3 návrhu od úlohy po commit a proud změn.
- **Crates:** `musubi-engine`.
- **Obsah:** stavový automat účtu (3.1); plánovač nad frontou úloh v `ControlStore` s prioritami a omezovači; zapisovatel tenanta (jeden na tenanta); příjem stránky (dekódování a rozbalení výskytů před transakcí, jedna transakce na stránku); sloučení do entity s jedním umístěním; žurnál; sběrnice změn v paměti; slučování oznámení v okně 100–200 ms; obnova watch kanálů podle `expiration`; pojistné dotazování; posun horizontu indexu výskytů.
- **Přijetí** (vše proti `FakeProvider` a K1):
  - připojení: data okna kolem dneška jsou v úložišti a v žurnálu dřív než výsledek úplného čtení;
  - nezměněný validátor: žádný zápis, žádný záznam v žurnálu;
  - mazání podle nepřítomnosti jen po úplném čtení; pojistka hromadného mazání pozdrží změnu a ověří ji druhým čtením;
  - `CursorExpired` vede na úplné čtení bez duplicit;
  - deset oznámení během 150 ms vyvolá jeden delta požadavek;
  - pronajatá úloha po restartu procesu znovu doběhne, žádná se neztratí ani nespustí dvakrát souběžně;
  - `ReauthRequired` přepne účet do stavu „vyžaduje přihlášení" a dotazování se zastaví;
  - chybějící kalendář v discovery není smazání, pokud discovery není úplné;
  - zrušený výskyt importované série (cizí iCalUID) se k předloze připojí podle `recurringEventId` a nezobrazí se jako živý (otevřená otázka 3);
  - `RecurrenceError::TooExpensive` z rozbalení výskytů (série se v tomto okně nedá rozbalit) engine zviditelní u položky a nikdy ji nebere jako prázdnou sérii: nesmaže kvůli ní výskyty z indexu (test se sérií `FREQ=MINUTELY` se starým DTSTART). Rozhodnuto (review PR #13): když se série při novém příjmu nedá rozbalit do celého horizontu, engine zkusí kratší horizonty (dosavadní `indexed_until` položky, pak konec okna) a uloží nejdelší, který projde; bez řádků zůstane, jen když neprojde žádný (test s úpravou série). „U položky" znamená `RangePage::unindexed` spolu se stavem indexu entity (`indexed_until`), které ukáže API z K6; žádný nový sloupec s chybou.
- **Závisí na:** K1, K2. Na K4 ne: engine i jeho testy pracují jen s traity.
- **Souběžně:** K6 a dobíhající K3, K4.

### K6. Server

- **Cíl:** veřejné API fáze 1 a provozní příkazy.
- **Crates:** `musubi-syncd`.
- **API:** `POST /v1/accounts` (OAuth odkaz s PKCE a jednorázovým `state` vázaným na tenanta), `GET /v1/accounts/{id}`, `GET /v1/collections`, `GET /v1/entities?from&to&expand=occurrences` (stránkované, varianta jen s id), `GET /v1/entities/{id}?include=placements`, `GET /v1/items/{id}?include=raw`, `GET /v1/changes?since`, `GET /v1/stream` (SSE), `POST /v1/tokens`, webhook Googlu, správcovská volání (tenant, klíč API, statistiky úložiště). Specifikace OpenAPI je soubor v repozitáři; generované SDK ne.
- **Přijetí:**
  - průkaz jiného tenanta, prošlý token a token bez rozsahu dostanou `401`/`403` a žádná data (testy na každou cestu);
  - klíč API je v `control.db` jen jako hash; krátkodobý token je podepsaný Ed25519 a ověří se bez dotazu do databáze;
  - šifrovaný token účtu přenesený do jiného řádku nejde dešifrovat (AEAD s vazbou na tenanta a účet);
  - webhook s neznámým kanálem nebo špatným tokenem kanálu je odmítnut a nic nezařadí; platný odpoví do 50 ms;
  - SSE doručí kurzor po commitu; klient se starým kurzorem dostane „nutný nový úvodní sync";
  - `musubi-syncd backup` a `restore` fungují nad běžícím, respektive zastaveným uzlem.
- **Zpevnění po bezpečnostní revizi (krok 1):** krátkodobý token platí nejvýš 15 minut a nese id podpisového klíče (`mt1.<kid>.<payload>.<podpis>`), zapečetěný token účtu nese id klíče v hlavičce i v AAD; správcovský klíč musí mít aspoň 32 znaků, nesmí vypadat jako klíč API ani token a porovnává se v konstantním čase. Cesty mimo `/v1/stream` a zálohu mají společný limit souběhu a časový limit 30 s (`503`), těla požadavků nejvýš 64 KiB. Oznámení o commitu jdou přes `watch` kanál pro každého tenanta (ne společný `broadcast`); tenant má nejvýš 16 otevřených streamů (další dostane `429`), stream tokenu končí s jeho `exp` a stream klíče do minuty po jeho odvolání. Kurzor za hlavou žurnálu dostane `410 cursor_ahead` (uzel obnovený ze starší zálohy). Zálohy, obnovená data a datový adresář mají práva `0700`/`0600`; `restore` kopíruje přes dočasný soubor, `fsync` a přejmenování; po chybě nebo pádu stačí `restore` spustit znovu (fáze 3, kapitola 3.5: rozepsanou obnovu smaže sám, log přijetí nechá).
- **Podmínka kroku 2:** smazání tenanta nebo účtu zastaví jeho watch kanály dřív, než se smažou tokeny účtu. Splněno v kroku 2: `DELETE /v1/admin/tenants/{id}` volá pro každý účet `Engine::remove_account` (kanály se odhlásí s tokeny účtu), teprve potom smaže řádky, úložiště a kanál oznámení tenanta. Samostatné mazání účtu API fáze 1 nemá.
- **Krok 2 (spojení s K4 a K5):** uzel staví `Engine` nad `musubi-google` a sdíleným `CommitBus` (commit tenanta → `notify` → SSE) a `serve` ho spouští. Callback OAuth uloží v jedné transakci zapečetěný token a úlohu `Engine::discovery` (zjištění kolekcí, `connecting` → `active`). Webhook po `PushSource::verify` zařadí `Engine::push_job` a odpoví do 50 ms. Adresa kanálů je `public_url` + `v1/webhooks/google`. `GET /v1/entities` vrací `unindexed`. Existující datový adresář dostane při startu i při `restore` práva `0700`; soubory zálohy (`VACUUM INTO`) vznikají rovnou s `0600` a rodičovské adresáře zálohy s `0700`. Celou cestu ověřuje test `google_account_syncs_end_to_end_and_removal_stops_its_channel` proti falešnému serveru Google z K3.
- **Závisí na:** K1 (čtecí API může začít hned); K4 a K5 pro spojení.
- **Souběžně:** K5.

### K7. Důkaz: crash testy, záloha v CI, benchmarky

- **Cíl:** projít kritéria hotovosti z kapitoly 1 na celé binárce proti falešnému serveru.
- **Crates:** `musubi-testkit` (harness a generátor zátěže), testy v `musubi-syncd`.
- **Přijetí:** testy a benchmarky z kapitoly 6 procházejí s rozpočty níže.
- **Závisí na:** K3, K4, K5, K6.
- **Souběžně:** crash testy a benchmarky jsou nezávislé; měření na ext4/disku s PLP běží souběžně, pokud je stroj k dispozici.

### K8. Živá kontrola proti Google (spouští uživatel)

- **Cíl:** potvrdit, že falešný server se chová jako Google, změřit skutečnou odezvu a provést T8.
- **Kdo:** uživatel, na vlastním testovacím účtu Google a vlastním projektu GCP. Agent ani CI se na živé účty nepřipojují.
- **Výstup:** `docs/research/phase1/live-google.md` s čísly a odchylkami; zaznamenané odpovědi jako fixtures pro K3 (bez osobních dat).
- **Závisí na:** K7.
- **Souběžně:** nic.

### K9. Uzavření známých nedodělků před fází 2

- **Cíl:** opravit, co zbylo z K6–K8, každé s testem, který bez opravy selže.
- **Hotovo:**
  - osiřelý kanál Google po pádu (kapitola 9, bod 5);
  - `serve` skončí na SIGINT i SIGTERM: otevřená spojení (stream `/v1/stream`) přeruší po 5 s, běžící práci počká nejvýš dalších 5 s; test pošle signál binárce s otevřeným streamem;
  - kolekce jen pro úplné čtení zůstane taková, dokud delta neprojde: úplné čtení, které skončí až po termínu nového pokusu o deltu (24 h), už nehlásí chybu ani neodkládá; nepovedený pokus nastaví další den;
  - soubory zálohy tenanta vznikají rovnou s právy `0600` (dřív je `backup` až dodatečně měnil);
  - SSE navázané s `Last-Event-ID` = hlava − 1 dostane hlavu a pak každý další commit jednou (jen test, chování bylo správné);
  - trvalou chybu poskytovatele loguje jen engine (s úlohou a kolekcí), adaptér Google už ne.
- **Už hotové dřív (beze změny):** odebrání tolerující NotFound a test `removal_during_a_discovery`, nízké nálezy kroku 2 K6 (1)–(4), odebrání tenanta z `CommitBus`, adresář dat `0700` a `VACUUM INTO` do souboru `0600`.

## 6. Testovací strategie

### 6.1 Vrstvy

| Vrstva | Co | Kde běží |
| --- | --- | --- |
| jednotkové a `proptest` | kodek, rekurence, čisté funkce enginu | každý PR |
| kontraktní testy úložiště | invarianty z kapitoly 3.3 proti `musubi-store-sqlite` (později i PG) | každý PR |
| konformační sada transportu | scénáře z kapitoly 6.3 návrhu, bod 2, proti falešnému Google | každý PR |
| crash testy `kill -9` | celá binárka proti falešnému Google | krátce v PR, dlouze v noci |
| záloha a obnova | celá binárka | každý PR |
| benchmarky | cíle z 5.1 | malé měřítko v PR, plné v noci |
| živá kontrola | skutečný Google | ručně, uživatel |

### 6.2 Falešný server Google

Viz K3. Je to jediný „poskytovatel" v CI. Scénáře jsou jazykově neutrální JSON (kapitola 6.3 návrhu), takže jdou později převzít i pro CalDAV. Pravdivost serveru se ověřuje proti zaznamenaným odpovědím z K8 a každá známá odchylka je zapsaná.

### 6.3 Crash testy `kill -9`

- Harness spustí `musubi-syncd` jako podproces nad falešným serverem se seedem a s úvodním i inkrementálním syncem a skriptovanými změnami.
- V náhodném okamžiku pošle `SIGKILL`, proces znovu spustí a nechá ho doběhnout do klidu.
- Body vraždy se vybírají i cíleně: uprostřed `apply_page`, během `TRUNCATE`, mezi commitem a odesláním do SSE, během obnovy watch kanálu, během zálohy.
- Po doběhnutí platí:
  - množina položek a jejich validátorů se rovná stavu falešného serveru (žádná ztráta);
  - jedna položka na vzdálený klíč a jedna entita na položku (žádné duplicity);
  - `seq` v žurnálu je rostoucí a žádná hodnota se neopakuje;
  - klient, který četl `/changes` před pádem, po pádu nepřeskočí žádnou změnu;
  - žádná úloha ve frontě nezůstala pronajatá navždy.
- PR: 20 vražd. Noc: 1 000 vražd a nahlášený seed každé chyby.
- **Provedení (K7):** test `musubi-syncd/tests/crash.rs`, harness (podproces, náhodný generátor, klient API) v `musubi_testkit::harness`. Sudá kola vraždí v náhodném okamžiku 0–1,5 s zátěže, lichá kola střídají body `apply-page`, `truncate`, `commit-sse` a `backup`, každé dvacáté kolo vraždí hned po požadavku na nový watch kanál (obnova kanálu se pozná u falešného serveru, bod v procesu nepotřebuje). Po každé vraždě uzel nic nebudí kromě vlastního doběhnutí při startu; pak se ověří všech pět invariantů a sledující klient `/changes` a SSE.
- **Body vraždy jen v testu:** body jsou za cargo feature `crash-points` (`musubi-syncd` → `musubi-store-sqlite`), která je ve výchozím stavu vypnutá. Vyžaduje ji jen testovací cíl `crash` (`required-features`), takže `cargo build --release` ani běžné `cargo test` kód bodů vůbec nepřeloží. Proměnné `MUSUBI_CRASH_AT=<bod>[:<n>]` a `MUSUBI_WAL_HARD` (nižší limit WAL, aby malá data došla k `TRUNCATE`) čte jen kód za touto feature.
- **Noc:** `MUSUBI_SYNCD_CRASH_RUNS=50` běhů po 20 vraždách; každý neúspěšný běh vypíše seed a kolo, `MUSUBI_CRASH_SEED=<seed> MUSUBI_SYNCD_CRASH_RUNS=1` přehraje jeho plán (načasování vraždy samo reprodukovatelné není).
- **Co crash testy našly v enginu (opraveno v K7):**
  - změna u Googlu po snímku úplného čtení nebo před otevřením kanálu čekala na hodinové dotazování: po úplném čtení a po novém kanálu teď do 150 ms (`COALESCE`) následuje inkrement;
  - oznámení během výpadku uzlu se ztratila: `Engine::catch_up` při startu zařadí push úlohu pro každý kanál;
  - pronajaté úlohy po pádu čekaly na vypršení pronájmu a mohly zůstat dvakrát: `release_leases` při otevření uzlu uvolní pronájmy a sloučí duplicitní úlohy podle `dedup`;
  - úloha úplného čtení zabitá mezi commitem `finish` a naplánováním dalšího syncu nechala kolekci bez kanálu i bez úlohy navždy: taková úloha teď pokračuje inkrementem, který naplánování dodělá.

### 6.4 Záloha a obnova v CI

- Během běžícího syncu se udělá `musubi-syncd backup`, uzel se zastaví, adresář dat se smaže a `musubi-syncd restore` ho obnoví.
- Po startu se odpovědi `range` a `changes` rovnají stavu k okamžiku zálohy a engine potom dožene změny falešného serveru bez duplicit.
- Test počítá s pořadím `main.db` → `outbox.db`, i když `outbox.db` ve fázi 1 neexistuje.
- **Provedení (K7):** test `musubi-syncd/tests/backup.rs` v běžném `cargo test`. Záloha běží, zatímco inkrement visí na odezvě falešného serveru 5 s, a test ověří, že během zálohy žádný commit nedopadl. Obnovený uzel odpovídá jako v okamžiku zálohy, pak dožene novou změnu; prefix žurnálu zůstane a sedí počty položek proti falešnému serveru. Záloha tenanta obsahuje jen `main.db`.

### 6.5 Benchmarky

Měří je `musubi-testkit` (binárka `bench`) proti `musubi-syncd` a falešnému serveru s nastavitelnou odezvou. Běží na vývojovém stroji přes `scripts/ci.sh`: plný běh hlídá malé měřítko, `--nightly` plné rozpočty.

| # | Cíl (kapitola 5.1) | Jak | Rozpočet |
| --- | --- | --- | --- |
| B1 | první data po připojení | odezva falešného serveru 150 ms na požadavek; čas od návratu z OAuth (callback včetně výměny tokenu) po první událost (entitu) v `/changes`; změny kolekcí z discovery se nepočítají | pod 1 s |
| B2 | změna → proud změn s pushem | čas od odeslání oznámení po událost v SSE | pod 500 ms |
| B3 | dotaz na rozsah | tenant 5 000 událostí a 50 sérií, okno 1 týden a 1 měsíc; varianta s payloadem i jen s id; hustý rozsah se jen hlásí (fáze 0: 28 ms, jen id 6,8 ms) | p99 pod 10 ms |
| B4 | změny od kurzoru | `/changes` po 500 | p99 pod 10 ms |
| B5 | vlastní režie inkrementu | čas syncu minus čas strávený u falešného serveru | pod 20 ms |
| B6 | WAL | import 50 000 událostí se souběžnými čtenáři | největší WAL pod 256 MB |
| B7 | paměť aktora | 10 000 spících účtů, RSS na účet | pod 512 KiB na spící účet a nejvýš 128 vláken v každém okamžiku (žádné vlákno na účet ani tenanta) |
| B7n | vlákna v normálních mezích | 10 000 účtů, dotaz každých 120 s (spodní normální mez, každý dotaz zapisuje stav kolekce) | pod 512 KiB na účet a nejvýš 128 vláken v každém okamžiku |
| B8 | cena kodeku | `decode` na událost, mikrobenchmark | nahlásit a hlídat regresi |
| B9 | rekurence | 10 000 sérií v okně 2026–2031 (fáze 0: 2,2–3,1 s) | hlídat regresi |
| W1 | uzel v klidu | 0 a 2 spící účty, 10 s: v kolika sekundách se některé vlákno probudilo (`voluntary_ctxt_switches`), zapsané bajty a CPU | nejvýš 5 sekund z 10, 0,1 KiB/s a 5 ms CPU/s |
| W2 | cena dotazu | dotaz na nezměněnou kolekci 20 událostí, nejlevnější (`sync-token`) a nejdražší (bez ETagu) odpověď serveru | 64 a 95 KiB zapsaných na dotaz, 1 a 2,5 požadavku |
| W3 | cena změny | 2 účty nad falešným Googlem: dávka 50 vytvoření, úprav a smazání, 20 úprav po jedné | nejvýš jedno čtení na účet a okno `COALESCE`, v dávce 4,5 KiB zapsaných na změnu a 1 KiB za každé čtení, 125 KiB na jednotlivou změnu; nuly psané před WAL se nepočítají |

Provedení (K7):

- `bench` spouští sestavenou binárku `musubi-syncd` (vedle sebe, nebo `--syncd`) jako podproces a falešný server v sobě; `--only B1,B3` vybere část. `--smoke` běží v malém měřítku a hlídá volné meze z tabulky níže. Plné rozpočty hlídá `--nightly`.
- B3 nepoužívá seed falešného serveru (ten soustředí události do ±30 dní), ale vlastního tenanta: 4 950 jednotlivých událostí rozložených do ±2,5 roku a 50 otevřených týdenních sérií.
- B8 a B9 jsou benchmarky crates (`cargo bench -p musubi-google -p musubi-recurrence --benches`, `MUSUBI_BENCH_SMOKE=1` pro malé měřítko), protože `musubi-testkit` nesmí záviset na `musubi-google` ani `musubi-recurrence`. B9 používá syntetickou sadu (denní, týdenní, měsíční a roční pravidla ve třech zónách a plovoucí čas), ne korpus fáze 0, a hlídá horní mez fáze 0.

Výsledky (K7, plný běh na nečinném stroji, 20 jader, release):

| # | Naměřeno | Rozpočet |
| --- | --- | --- |
| B1 | nejhorší z 5: 464 ms (dřív 160 ms: měřilo se až po výměně tokenu a do první změny kolekce) | pod 1 s |
| B2 | nejhorší z 20: 307 ms (p50 304 ms; 150 ms je zpoždění `COALESCE`, 150 ms odezva falešného serveru) | pod 500 ms |
| B3 | p99 z 500: týden 1,0 ms (jen id 0,7 ms), měsíc 3,7 ms (jen id 1,2 ms) | pod 10 ms |
| B4 | p99 z 500: 1,0 ms | pod 10 ms |
| B5 | p99 z 20: 5,3 ms (p50 3,1 ms) | pod 20 ms |
| B6 | největší WAL 41 MB; import 7,7 s; čtenáři p99 15 ms, max 25 ms | pod 256 MB |
| B7 | 320 KiB na spící účet (10 000 účtů: 11 → 3 140 MiB); vlákna 24 → 73, žádné vlákno zapisovače | nahlásit |
| B7n | (listopad 2026, zapisovače ve sdíleném poolu) 173 KiB na účet při dotazu každých 120 s; vlákna nejvýš 76; B7 tamtéž 201 KiB a nejvýš 79 vláken | pod 512 KiB, nejvýš 128 vláken |
| B8 | 1,42 µs na událost | nahlásit |
| B9 | 0,70 s (2 349 408 výskytů) | pod 3,1 s |

- **B5 před opravou chybělo:** p99 50–57 ms. Webhook v `musubi-syncd` zařazoval push úlohu přímo do řídicího úložiště, takže čekala po `COALESCE` ještě na další tik pruhu (50 ms). Webhook teď volá `Engine::on_push` a pruh spí do splatnosti nejbližší úlohy (`ControlStore::next_due`); dřívější úloha ho probudí hned po commitu (`on_earlier_job`). Spánek končí nejpozději po 30 s; úloha, kterou najde až tahle mez, je chyba, takže se zaloguje a počítá (`late_wakes` ve `stats`). První noční běh na sdíleném runneru (4 jádra) pak měl p99 z 20 vzorků 42,6 ms při p50 3,4 ms; lokálně ani na 4 zatížených jádrech se to nezopakovalo. p99 z 20 je prostě nejhorší vzorek, proto B5 teď měří 200 vzorků (lokálně p99 4,7 ms).
- **B7 a vlákna:** dřív měl každý tenant vlastní vlákno zapisovače navždy, pak do `Config::writer_idle` (30 s) bez práce. Teď zapisovač vlastní vlákno nemá (kap. 9, bod 6): zápisy běží ve sdíleném blokovacím poolu tokio a nečinný zapisovač po `writer_idle` jen zavře svůj handle (test: zapisovač zavřený a znovu otevřený nic neztratí). Vlákna nerostou s počtem účtů ve spánku ani v normálních mezích: pracovní vlákna runtime (počet jader) a blokovací pool tokio (strop 512, nečinné vlákno končí po 10 s), který naplní jen souběžná práce, tedy úlohy pruhů (`sync_concurrency` + `background_concurrency`) a API. `bench` selže nad 128 vlákny v kterémkoli okamžiku běhu B7 i B7n nebo nad 512 KiB RSS na účet. Navazující práce: připojení 10 000 účtů trvalo 377 s (úplné čtení po jednom), měřit znovu s K8.
- **Noční B5 a B7 (listopad 2026):** B5 na CI občas naměřilo p99 125–158 ms při p50 3,5 ms. Jediný fsync s `FULL` na cestě od push notifikace k SSE mimo 150 ms koalescenčního okna, které B5 odečítá, byl pronájem úlohy (`lease_due`) v `control.db` (zařazení úlohy webhookem je také `FULL`, ale leží uvnitř okna) a jeho ocas na disku runneru je přesně tahle odlehlá hodnota (lokálně na btrfs zastávky 11–77 ms jen mezi probuzením pruhu a pronájmem, na tmpfs žádné). Pronájem se teď zapisuje s `NORMAL` (kap. 3.1), rozpočet zůstává 20 ms. B7 jednou našlo 1 116 vláken zapisovače: účty v běhu nespaly, jen byly v normálním režimu, takže People (bez push) se poprvé dotázalo asi 480 s po připojení, zatímco připojení 10 000 účtů trvá na CI 400–750 s, a zápis každého dotazu probudí zapisovač tenanta na `writer_idle`. B7 proto dává spící meze místo normálních, stejně jako D2.
- **Malý WAL sbírá commity (prosinec 2026):** první commit po checkpointu, který přesunul všechno, začne WAL znovu a SQLite přitom synchronizuje novou hlavičku, ať soubor zůstal, nebo byl zkrácen. Když se malý WAL přesouval 1 s po commitu, stál osamocený commit 4 synchronizace (hlavička, commit, WAL a `main.db` při checkpointu), teď 1. WAL pod 256 KiB s nepřesunutými commity zůstává i po zavření tenanta a další otevření na něj naváže: tenanti střídaní v omezeném počtu otevřených stojí v ustáleném stavu 2,3 až 3,0 synchronizace na dotaz se zápisem místo 6,0 (128 tenantů, 16 otevřených, 10 kol). Prvních pár zápisů stojí 2; commit jedné změněné události ale přidá asi 80 KiB WAL, takže třetí až čtvrtý překročí 256 KiB a zavření pak WAL přesune. Cena je místo na disku, nejvýš asi 0,3 MiB na zavřeného tenanta (`-wal` a `-shm`; změřeno 135 MiB pro 512 tenantů, dřív 5 MiB), u malých tenantů víc než samotný `main.db` (107 MiB vedle 96 MiB), a čtení WAL při prvním otevření: 2,1krát až 2,4krát pomalejší (dva střídané páry běhů s 512 tenanty, `heavy --measure`: p50 1,79 ms místo 0,85 ms a 1,08 ms místo 0,45 ms).
- **Commit přepisuje WAL, který už je dost dlouhý (prosinec 2026):** commit, který soubor WAL prodlouží, čeká na ext4 a XFS na dvě vyprázdnění mezipaměti disku: jedno pro rámce, druhé pro žurnál souborového systému s novou délkou. Přibalené SQLite navíc volalo `fsync` místo `fdatasync`, takže na žurnál (kvůli času změny) čekal i commit, který soubor jen přepsal. SQLite se teď překládá s `HAVE_FDATASYNC` a zapisovač drží za posledním rámcem aspoň 128 KiB nul: soubor prodlužuje na mocninu dvou, nejvýš na 4 MiB, a nuly synchronizuje až příští commit. Změřeno ve VM na virtio disku, 60 commitů po 250 ms na ext4: 2,02 → 1,15 vyprázdnění na commit, p50 35 → 14 ms. Nad 4 MiB (dlouhá dávka nebo import) se soubor prodlužuje jako dřív. Zavření tenanta nuly odřízne (soubor zkrátí na poslední rámec), takže zavřený tenant zabírá stejně jako dřív; delší soubor zůstane jen otevřenému tenantovi a po pádu procesu, do dalšího zavření. Cena je zápis nul při každém prodloužení, takže tenant s pár commity na WAL nic nezíská. Změřeno ve VM na ext4, 512 tenantů po třech dotazech se zápisem, pět běhů starého a nového sestavení ve střídavém pořadí (mediány): dva commity p50 11,5 → 11,2 ms a p99 30 → 26 ms, 47 → 51 KiB na commit, zastavení 4,7 → 8,9 ms, soubory WAL po zavření 99 MiB v obou. Na btrfs jsou vyprázdnění vždy dvě, proto se tam WAL dopředu nepíše; stejně tak na každém jiném souborovém systému, na kterém přínos není změřený.
- **Úklid WAL napříč tenanty:** sdílené vlákno checkpointů zdrží PASSIVE ostatních tenantů o 0,3–0,5 s za pomalý `TRUNCATE`. V B2 a B3 (jeden tenant) se to neprojeví; dopad na čtenáře během importu ukazuje B6.

**Malé měřítko dá verdikt i na vytíženém stroji.** Časy v něm mají volné meze (rozpočet krát `smoke_factor` v `bench`) a u časů, které čekají na disk, se soudí jen mediány. Krok `bench-smoke` proto nečeká na volný stroj a končí vždy splněno, nebo nesplněno. Krok `bench-smoke-crates` (B8, B9, D3) má meze blízko naměřených hodnot, a proto soudí čas procesoru vlastního vlákna (`CLOCK_THREAD_CPUTIME_ID`), do kterého se čekání na procesor nepočítá; čas na hodinách jen vypíše. Meze zůstaly stejné. Na jádře sdíleném se čtyřmi dalšími vytíženými procesy trvaly B8 a B9 na hodinách pětkrát déle (6,4 µs a 0,51 s, obojí nad mezí), jejich čas procesoru se nezměnil (1,27 µs a 0,10 s). Přísné rozpočty soudí jen `--nightly`.

Co která kontrola zachytí:

- **Volná mez** zachytí pod zátěží zhruba trojnásobné zpomalení, v klidu až mnohem větší (poslední sloupec tabulky proti naměřeným hodnotám).
- **Vzorek minus vlastní měření disku** (Z7 a B5, medián, mez dvojnásobek rozpočtu: 30 a 40 ms) z velké části nezávisí na tom, jak rychlý je disk zrovna teď. Při zátěži 11 až 30 dal v Z7 beze změny 6,7 až 15,0 ms, s úklidem WAL outboxu v každém zápisu 37,4 a 43,7 ms, takže takové zpomalení zachytí. S jednou synchronizací navíc dal 16,5 a 23,8 ms, a tu od šumu nerozliší.
- **Jednu synchronizaci navíc** zachytí jen přesný počet: test `crates/musubi-syncd/tests/syncs.rs` pustí skutečný uzel a spočítá na úrovni systémových volání každý `fsync` a `fdatasync` zápisu a změny z Googlu, zvlášť pro log přijetí, `main.db`, outbox a `control.db`, i po checkpointu. Na rychlosti stroje nezávisí. Obě úpravy z předchozího bodu v něm padají.

„V klidu" je z 23. 12. 2026, Intel Core Ultra 7 265K, jádra 0–7, btrfs na disku bez PLP; ostatní procesy braly 0,13 CPU. „Pod zátěží" je horší ze dvou běhů téhož dne při zátěži 15 až 21, kdy běžely tři části `bench --smoke` najednou a jeden sync trval kolem 16 ms.

| # | V klidu | Pod zátěží | Mez v malém |
| --- | --- | --- | --- |
| B1, jediný vzorek | 884 ms | 1 079 ms | 4 s (×4) |
| B2 | 307 ms | 342 ms | 1 s (×2) |
| B3, B3t (`kind=event`), B4 | nejvýš 1,1 ms | 1,3 ms | 50 ms (×5) |
| B5, medián | 10,5 ms | 21,4 ms | 200 ms (×10) |
| B7, B7n | 1 498 KiB na účet | 1 591 KiB | 2 560 KiB (×5: pevný růst uzlu se dělí 20 účty místo 10 000) |
| Z2, medián | 10,7 ms | 169,4 ms | 500 ms (×10) |
| Z7, medián | 10,8 ms | 90,4 ms | 300 ms (×20) |
| B8 | 1,26 a 1,42 µs | 1,49 µs | 5 µs, platí i pro plné měřítko |
| B9 | 0,10 s | 0,14 s | 0,31 s |

B6 (velikost WAL) a počty požadavků a vláken na rychlosti stroje nezávisí. B3, B3t a B4 berou i v malém 200 vzorků, protože p99 z méně než 100 je nejhorší vzorek.

**W1 až W3 jsou počty, ne časy** (`counts.rs`): v malém i plném běhu mají stejnou velikost i meze. Naměřeno 24. 12. 2026, ostré sestavení, jádro 7.3.9; vedle něj týž uzel bez #166. Všechno v klidu. btrfs: dva běhy. ext4 a XFS: vývojové sestavení, čtyři běhy a bez #166 tři, ve virtuálním stroji se čtyřmi CPU, na obrazu 2 GiB přes smyčkové zařízení. Sloupec bez #166 je rozsah přes všechny tři.

| | btrfs | ext4 | XFS | Bez #166 | Mez |
| --- | --- | --- | --- | --- | --- |
| W1, sekundy z 10, v nichž uzel běžel | 2 | 2 | 2 | 2 | 5 |
| W2 se sync tokenem, KiB na dotaz | 52,9–53,4 | 52,9 | 52,9 | 56,7–57,0 | 64 |
| W2 bez ETagu, KiB na dotaz | 77,1–78,3 | 78,0–78,3 | 78,0–78,3 | 78,3–80,0 | 95 |
| W3 dávka vytvoření, KiB na změnu | 4,4–4,6 | 4,5–4,9 | 4,2–4,6 | 4,2–4,7 | 6,5 při dvou čteních |
| W3 dávka úprav, KiB na změnu | 3,2–3,6 | 3,2–3,4 | 2,8–3,5 | 3,4–4,6 | 6,5 při dvou čteních |
| W3 dávka smazání, KiB na změnu | 3,3–3,4 | 2,6–4,5 | 2,8–4,5 | 2,7–4,6 | 6,5 při dvou čteních |
| W3 jednotlivá úprava, KiB | 115,1–115,5 | 110,6–115,5 | 114,7–115,5 | 138,4–144,1 | 125 |

Meze platí na všech třech souborových systémech. Na ext4 a XFS píše uzel před WAL `main.db` a log přijatých zápisů nuly (`phase3.md` 3.1), podle téže funkce (`gains_from_ahead`), jejíž výsledek při startu vypíše pro adresář dat i pro adresář toho logu, protože ten může ležet jinde. Bench odečte nuly před WAL. Kolik jich bylo, zjistí z commitů v souboru a z pravidla uzlu (`wal.rs` v `musubi-testkit`): po commitu, za kterým zbývá méně než 128 KiB, se soubor doplní na mocninu dvou, nejvýš na 4 MiB. Zbytek prodloužení jsou rámce a ty se neodečítají nikdy. Délky WAL se na začátku i na konci fáze čtou před `wchar` i po něm a platí, jen když se shodují a každá je 0, konec rámce nebo krok růstu; jiná délka je zápis nul zastavený uprostřed. Shodu s uzlem hlídá `tests/checkpoint.rs` v `musubi-store-sqlite`. Log přijatých zápisů ve W1 až W3 neroste, neodečítá se z něj nic. Když uzel řádek nevypíše (starší sestavení) nebo se nuly od rámců rozlišit nedají nebo se délky neustálí, jsou řádky se zapsanými bajty NOT VALID a ostatní se posoudí. Nuly přicházejí po skocích, které soubor zdvojnásobí, takže fáze má celý skok, nebo žádný, a mez nad součtem by hlídala jen to, kam skok padl. S nulami vychází na ext4 a XFS dotaz bez ETagu na 104–105 KiB, změna v dávce vytvoření na 9,3–10,0 a jednotlivá úprava na 187–195 KiB, s #166 i bez něj.

Mez jednotlivé úpravy leží mezi uzlem s #166 a bez něj a pustí navíc dva zápisy 4 KiB. Dvacet úprav se měří jako jedna fáze: commity `control.db`, které doběhnou až po oznámení změny, by jinak nepatřily k žádné. Ve W2 a v dávkách se obě sestavení liší jen o málo, jejich meze proto #166 nehlídají. Když zápisů právem přibude, mez se posune podle nového měření.

Časovač, který uzel budí každou sekundu, dá ve W1 10 sekund z 10 a mezí neprojde (vyzkoušeno na checkpointeru). Sekundy se počítají místo probuzení proto, že jednorázová událost na zatíženém stroji probudí všechna vlákna naráz a počet probuzení pak přeroste i mez, která by časovač chytila. Dávka se na pomalejším stroji rozdělí do více čtení a každé stojí asi 1 KiB na změnu, proto mez dávky počítá s čteními, která opravdu proběhla, a ta mají vlastní strop.

Zapsané bajty (`wchar`) zahrnují i odpovědi na sockety. Synchronizace disku v nich vidět nejsou; počet commitů hlídá `cost.rs` v `musubi-engine`.

**Plný běh soudí v Z7 a B5 uzel, ne disk.** Zápis v Z7 čeká na čtyři synchronizace za sebou (přijetí, promítnutí, `Sent`, stav poskytovatele s výsledkem; po checkpointu `main.db` ještě na pátou, viz `phase3.md` 4.1), inkrement v B5 na jednu (commit poslední stránky, který nese změnu i stav kolekce), takže oba časy určuje hlavně disk. Těsně před každým vzorkem se proto změří samotný disk se stejným sledem synchronizací ve stejném souborovém systému: za zápis do logu přepis 4 KiB a `fdatasync` (log na ext4 a XFS píše do rezervy z nul, `phase3.md` 3.1), za commit v `main.db` přepis tří rámců WAL a `fdatasync`.

- Rozpočty jsou v Z7 p50 pod 15 ms a p99 pod 20 ms z 2 000 zápisů, v B5 p99 pod 20 ms z 200.
- Každý se posuzuje, jen když je tentýž percentil samotného disku pod polovinou meze (u p50 v Z7 pod 7,5 ms). Jinak je výsledek NOT VALID: ani splněno, ani nesplněno. Souhrn `scripts/ci.sh` takový krok jmenuje hned pod výsledkem a běh kvůli němu není zelený.
- Hlásí se i, o kolik byl každý vzorek delší než měření disku těsně před ním. Dvě chvíle disku se liší, takže jednotlivý rozdíl může být i záporný a jeho p99 určují hlavně zásahy disku; o uzlu vypovídá p50.

První plný běh Z7 (23. 12. 2026, `heavy --measure`) padl na pomalý disk: samotný disk p50 43,5 ms a p99 98,0 ms, Z7 p50 58,0 ms a p99 127,1 ms, takže je celý NOT VALID.

Přijetí zápisu (p99 pod 10 ms, během importu téhož tenanta pod 20 ms) se měří až ve fázi 3, se souborem outboxu. Odezvu Googlu změří K8.

### 6.6 Živá kontrola (K8)

Předpoklady, které zajistí uživatel:

- testovací účet Google bez osobních dat a vlastní projekt GCP s OAuth klientem; aplikace zůstane neověřená (strop 100 nových uživatelů celkem nevadí);
- veřejná HTTPS adresa pro webhook (tunel); bez ní proběhne kontrola jen s dotazováním a B2 se živě nezměří.

Kroky:

1. Připojit účet; změřit čas do prvních dat (B1 živě).
2. V Google Kalendáři vytvořit, upravit a smazat událost; změřit čas od uložení v UI po SSE.
3. Vytvořit sérii, upravit jeden výskyt a jeden zrušit; porovnat výskyty z `/v1/entities` s UI.
4. Celodenní událost a událost v jiné zóně než kalendář.
5. **T8:** `events.watch` s `expiration` nastavenou na teď + 30 dní a druhý požadavek bez `expiration`; zapsat vrácené `expiration`.
6. Nechat běžet přes noc; zkontrolovat, že se watch kanál obnovil podle `expiration` a nic se neztratilo.
7. Zaznamenat odpovědi (bez osobních dat) pro fixtures K3 a velikost surových těl pro rozhodnutí o kompresi.
8. Ověřit předpoklady adaptéru K4: jaký stav vrací Google na prošlý nebo odmítnutý `pageToken` uloženého kurzoru (K4 četl 400 jako `CursorExpired`) a zda `originalStartTime` přichází i bez `timeZone` (K4 pak čte čas v Etc/UTC; korelace porovnává okamžiky). **Výsledek:** vymyšlený `pageToken` dá `400 invalid`, vymyšlený `syncToken` `410`; K8b proto čte jako `CursorExpired` jen `410` a `400 invalid` u `pageToken` začne stránkování znovu (nejvýš dvakrát). `originalStartTime` přišel vždy s `timeZone`.

9. **K8a:** odebírat veřejný kalendář svátků (např. `cs.czech#holiday@group.v.calendar.google.com`). Ze záznamu serveru zapsat status a tělo odpovědi na `events.watch`, na deltu se `syncToken` a zda poslední stránka úplného čtení nese `nextSyncToken`. Adaptér je teď loguje: „events.list: cursor expired“, „permanent provider error“ a „last events.list page without nextSyncToken“. Potvrdit nebo opravit odchylky „Quirks“ ve `crates/musubi-testkit/FIDELITY.md` **(neověřeno)**. Ověřit, že kolekce nepadá do smyčky: má `error` s odkladem a watch se po odmítnutí znovu zkouší nejdřív za den. **Výsledek:** úplné čtení nese `nextSyncToken`, ten hned vrací `410`, watch `400 pushNotSupportedForRequestedResource`; „Quirks" ve FIDELITY.md jsou ověřené. Pojistka držela, ale chyba zůstávala napořád; K8b takovou kolekci čte jen úplně v intervalu dotazování, bez chyby.

Výsledek je v [`docs/research/phase1/live-google.md`](../research/phase1/live-google.md) a podle něj se upravila kapitola 5.1 návrhu. Shrnutí: B1 živě asi 1,4 s od OAuth callbacku po první kolekci (bez přesného t0); od uložení v UI po SSE 3,0–7,5 s; T8 dal bez `expiration` přesně 7 dní a s teď + 30 dní 30 dní; série, výskyty, celodenní a cizí zóna odpovídají UI. Kroky 1–9 jsou hotové: kanál se 17. 11. obnovil podle plánu a změny po obnově přišly pushem; ztrátu přes noc v kroku 6 nebylo čím ověřit, protože se v kalendáři nic neměnilo ([kapitola 9](../research/phase1/live-google.md#9-obnova-kanálu-krok-6)).

## 7. CI

Platný seznam kontrol je v `scripts/ci/steps.toml`. Spouští je `scripts/ci.sh` na vývojovém stroji (viz `CONTRIBUTING.md`); workflow `.github/workflows/ci.yml` volá tentýž skript a na GitHubu je zatím vypnutý. Tabulka níže je původní plán fáze 1.

| Job | Příkaz | Kdy |
| --- | --- | --- |
| fmt | `cargo fmt --all --check` | PR, `main` |
| clippy | `cargo clippy --workspace --all-targets --locked -- -D warnings` | PR, `main` |
| test | `cargo test --workspace --locked` (včetně kontraktních testů, zálohy a obnovy, krátkých crash testů) | PR, `main` |
| deny | `cargo deny check` (licence, advisories, bans, sources) přes `EmbarkStudios/cargo-deny-action` | PR, `main`, denně |
| bench-smoke | `cargo build --release --locked -p musubi-syncd -p musubi-testkit --bins`, `target/release/bench --smoke` a benchmarky crates B8, B9 v malém měřítku | PR |
| nightly | dlouhé crash testy, plné benchmarky, fuzz rekurence | v noci |

Od K0 byly bench-smoke a nightly zástupné joby; K7 je nahradil. Job test navíc pouští 20 vražd celé binárky (`cargo test -p musubi-syncd --features crash-points --release --locked --test crash`), nightly 1 000 a plné benchmarky. K1 do nightly přidal `kill -9` uprostřed `apply_page` s 1000 koly (`MUSUBI_CRASH_ROUNDS`), v PR běží 200. Fuzz rekurence (K2) běží v nočním jobu `fuzz-recurrence`. Toolchain instaluje `rustup toolchain install` z `rust-toolchain.toml`, bez další akce.

`deny.toml`:

Ověřeno v K0 (cargo-deny 0.20) proti dnešnímu stromu a proti zkušebnímu crate se všemi plánovanými závislostmi z kapitoly 2 v aktuálních verzích (`reqwest` 0.13, `axum` 0.8, `rusqlite` 0.42, `oauth2` 5, `jsonwebtoken` 11.1 `rust_crypto`, `governor` 0.10 atd.):

- **licence:** povolené MIT, Apache-2.0, BSD-2-Clause, BSD-3-Clause, ISC, Unicode-3.0, Zlib. Další jen výjimkou po jednotlivých crates s důvodem. Copyleft (GPL, LGPL, AGPL, EUPL, MPL) zakázaný. Plný strom potřebuje BSD-3-Clause (`curve25519-dalek`, `ed25519-dalek`, `subtle`, `matchit`), ISC (`rustls-webpki`, `untrusted`), Unicode-3.0 (ICU přes `url`) a Zlib (`foldhash`); BSD-2-Clause zatím nic nepotřebuje, zůstává jako běžná permisivní licence. Jediná licence mimo seznam je CDLA-Permissive-2.0 u `webpki-root-certs` (přes `reqwest` 0.13 s rustls): K4 přidá výjimku `[[licenses.exceptions]]` jen pro tento crate s důvodem (permisivní licence dat kořenových certifikátů);
- **advisories:** zakázané včetně stažených verzí (`yanked = "deny"` výslovně, výchozí hodnota cargo-deny je jen varování), bez výjimek. Zkušební strom z K0 ukázal RUSTSEC-2023-0071 (`rsa` 0.9) a RUSTSEC-2026-0387 (`crypto-bigint` 0.5 přes `p256`/`p384`), obojí přes `jsonwebtoken` `rust_crypto`. K6 rozhodl podepisovat krátkodobé tokeny Ed25519 přímo přes `ring` (už ve stromu kvůli rustls) s vlastním malým formátem tokenu, bez `jsonwebtoken`, takže obě hlášení odpadla a výjimka pro RUSTSEC-2023-0071 z `deny.toml` zmizela;
- **bans:** `multiple-versions` jako chyba; každá výjimka (`skip`) s důvodem a crate, který ji tahá, přidá ten kontrolní bod, který závislost přináší. K0 žádnou nepotřebuje. Předpoklad fáze 0 o `p256`/`p384` a `ed25519-dalek` neplatí: dvě verze těchto crates tahá `openidconnect`, který fáze 1 nepoužívá. Plný strom místo toho potřebuje výjimky pro `base64` 0.22/0.23, `getrandom` 0.2/0.3/0.4, `hashbrown` 0.14/0.16/0.17, `rand` 0.8/0.9 (s `rand_chacha`, `rand_core`), `syn` 2/3, `thiserror` 1/2 (s `thiserror-impl`, přes `oauth2`) a `r-efi` 5/6. Dalším duplicitám se vyhneme volbou verzí: `sha2` 0.10 a `aes-gcm` 0.10 (stejná generace RustCrypto jako `jsonwebtoken`), `tower-http` 0.6 (stejně jako `reqwest`). `oauth2` s `default-features = false` (jinak tahá `reqwest` 0.12) a vlastním HTTP klientem. `reqwest` 0.13 s funkcí `rustls` tahá `aws-lc-rs` (C a CMake), který návrh odmítl; K4 použije `rustls-no-provider` s `ring`. Interní závislosti ve workspace mají `version` vedle `path`, jinak je `wildcards = "deny"` hlásí. Směr závislostí `cargo-deny` nehlídá (kapitola 2). K6 `oauth2`, `jsonwebtoken`, `aes-gcm` ani `sha2` nepřidal (vše přes `ring`), takže výjimky předpokládané kvůli nim nejsou potřeba;
- **sources:** jen crates.io; git závislosti zakázané (převzaté jádro `rrule` je vendored kód, ne git závislost).

`LIBSQLITE3_FLAGS="-DSQLITE_DEFAULT_MEMSTATUS=0 -DHAVE_FDATASYNC"` je v `.cargo/config.toml`, takže platí lokálně i v CI. Test v K1 ověří, že build první volbu opravdu má (`PRAGMA compile_options`). Druhou SQLite nehlásí, test proto kontroluje proměnnou, se kterou se překládalo.

Přehled licencí pro distribuci (`cargo-about`) přijde s prvním vydáním binárky, ne ve fázi 1.

## 8. Mimo rozsah fáze 1

- Jakýkoli zápis k poskytovateli: `POST /v1/mutations`, soubor outboxu, doručení, podmíněné zápisy, konflikty (fáze 3).
- Druhé umístění, průmět, `lift`, rozeslání, pravidla, plánování mezi tenanty, free/busy.
- CalDAV, iCloud, CardDAV, Google Tasks, People API, Microsoft Graph; `musubi-ical`, calcard a vrstva záplat.
- Vlastní VTIMEZONE a mapa Windows zón (fáze 2 a 7).
- Ověřování tokenů z vnějšího IdP (OIDC, fáze 8).
- Backend PostgreSQL, průběžný odvoz WAL, úložiště objektů. Zálohy jsou ve fázi 1 jen snímky.
- Komprese surové vrstvy. Rozhodnuto po K8: živá těla Googlu mají průměrně 1 000 B (312–1 085 B, 219 těl), surová vrstva zůstává ve fázi 1 nekomprimovaná. Úspora zstd po řádcích na tak malých tělech se na živých datech neměřila; vrátíme se k ní se slovníkem na tenanta, až to ukáže velikost úložiště (pošta).
- Group commit nebo sdílený accept log: měří se jako vstupní podmínka fáze 3.
- Odchozí webhooky pro aplikace, export tenanta, generované SDK, obraz kontejneru, `cargo-about`.
- Exportér metrik (Prometheus, OpenTelemetry). Metriky z podmínky 8 jsou ve fázi 1 v `stats()`, ve správcovském volání a v logu `tracing`.
- Směrování tenantů mezi uzly a víc uzlů vůbec.
- Srovnání s kodeky Musubi.

## 9. Otevřené otázky

Rozhodnuto (koordinátor, 11. 11. 2026): soubor outboxu se implementuje ve fázi 3. Fáze 1 má jen jméno souboru, pořadí zálohy a signatury.

1. **Stroj pro měření ext4/XFS a disku s PLP.** Bez něj zůstane toto měření otevřené i po fázi 1.
2. **Testovací účet Google, projekt GCP a veřejná adresa pro webhook** pro K8.
3. **Uid zrušeného výskytu importované série.** Rozhodnuto (koordinátor, 11. 11. 2026, K5): vazbu na sérii nese `RemoteObject::master: Option<RemoteKey>` (Google `recurringEventId`). `Correlation` tvar nemění; `Correlation.uid` je neprůhledný klíč série daný poskytovatelem (remote key předlohy: vlastní klíč u předlohy a samostatné události, `master` u výjimky), **ne** iCalUID. Úložiště se nemění, páruje dál podle (kolekce, uid, recurrence_id). Zrušený výskyt je živá položka bez řádků výskytů, která potlačí výskyt předlohy; živě se neukáže.
4. **Přeskok vpřed u drahých sérií (oprava 12 z `recurrence.md`, odložena).** `TooExpensive` dnes znamená „v tomto okně nerozbalitelné". Známé případy: `FREQ=MINUTELY` (nebo `SECONDLY`) se starým DTSTART, kde okno leží za rozpočtem 1 000 000 vygenerovaných okamžiků, a nemožné pravidlo jako `BYMONTH=2;BYMONTHDAY=30` daleko od DTSTART (jádro skončí po `MAX_ITER_LOOP` = 100 000 prázdných period, `was_limited`). Otázka: zda a kdy doplnit přeskok na začátek okna; do té doby to K5 hlásí, nemlčí.
5. **Osiřelý kanál Google po pádu (K7).** Vyřešeno v K9. Pád mezi `subscribe` a `put_channel` (obnova kanálu i `ensure_channel`) nebo ztracená odpověď na `events.watch` nechávala kanál u Googlu běžet do vypršení (≤ 7 dní). Teď id kanálu volí engine (`PushSource::subscribe` dostane `channel: &ChannelId`, formát `{kolekce}-{ns}`) a před voláním ho uloží jako čekající kanál (`ChannelState::Pending`; ve `control.db` mají `remote`, `resource`, `token` a `expiration` NULL, starší soubor se při otevření převede). Čekající kanál se nikdy neobnovuje, `catch_up` ho přeskočí a webhook na něj odpoví 404. Zastaví ho nejbližší úloha kolekce: synchronizace (`ensure_channel`) nebo obnova kanálu, s `resourceId` jiného kanálu téhož kalendáře (živě ověřeno 12. 11. 2026: všechny kanály kalendáře mají stejné `resourceId`, `stop` s cizím `resourceId` téhož kalendáře vrátí 204, zastavený nebo neznámý kanál 404, což se bere jako hotovo). Chyba `subscribe`, po které kanál určitě nevznikl (trvalé odmítnutí, omezení rychlosti, neplatný přístup), svůj čekající řádek smaže; ztracená odpověď, timeout nebo 5xx ho nechá. Odebrání účtu (i tenanta) zastaví čekající kanál s `resourceId` otevřeného kanálu téže kolekce, a to dřív než otevřené kanály, aby pád mezi nimi nenechal čekající řádek bez `resourceId`; bez otevřeného kanálu řádek jen smaže a kanál u Googlu vyprší (uložit `resourceId` ke kolekci by to řešilo; odloženo).
6. **Vlákna zapisovače v normálních mezích (navazuje na noční B7, listopad 2026).** Vyřešeno (listopad 2026, před K10). Účet v normálních mezích (dotaz každých 120–900 s) při každém dotazu zapíše stav kolekce a probouzel vlákno zapisovače tenanta na `writer_idle` (30 s), takže vláken bylo zhruba účty × `writer_idle` / interval dotazu: asi 2 500 pro 10 000 účtů při 120 s (noční B7 jich našlo 1 116). Rozhodnutí: zapisovač tenanta je teď jen handle úložiště za spravedlivým (FIFO) asynchronním zámkem tokio a zápis běží ve sdíleném blokovacím poolu runtime; vlákno patří poolu, ne tenantovi. Pořadí zápisů tenanta (pořadí příchodu), jeden zápis tenanta najednou, oznámení každého commitu jednou a před odpovědí volajícímu i to, že zápis po získání zámku doběhne i po zrušení volajícího, zůstávají; test `writes_of_many_tenants_keep_order_on_a_bounded_pool` (64 tenantů, pool dvou vláken) to ověřuje. Kratší `writer_idle` by vlákna jen zmenšil úměrně (1 s: asi 83 vláken a 83 nových vláken a otevření za sekundu při 10 000 účtech a 120 s) a dál by rostla s počtem účtů; pool N vlastních vláken s frontami tenantů by dělal totéž co blokovací pool s víc kódem. Naměřeno (B7n, 10 000 účtů, dotaz každých 120 s, 85 dotazů People za sekundu, 20 jader): nejvýš 76 vláken v kterémkoli okamžiku (24 na začátku), 173 KiB RSS na účet; B7 (spící, týž stroj): nejvýš 79 vláken, 201 KiB RSS na účet. B5 se tím nemění (A/B na témž stroji, p99 z 200: 4,3–14,4 ms proti 11,3–44,8 ms na `main`, rozptyl dává zatížení stroje).
