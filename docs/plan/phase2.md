# Fáze 2: Druhý adaptér a celá rodina pro čtení — implementační plán

Stav: návrh plánu, 12. 11. 2026. Vychází z [návrhu architektury, revize 7](../architecture/proposal.md), z [plánu fáze 1](phase1.md), z výsledků [fáze 0](../research/phase0/) a z [živé kontroly Googlu](../research/phase1/live-google.md). Co není ověřené, je označeno **(neověřeno)**. Rozhodnutí z kapitoly 11.4 návrhu plán neotevírá.

## 1. Cíl a kritéria hotovosti

Fáze 2 přidává druhý, protokolově úplně jiný adaptér: obecný CalDAV a CardDAV s iCloudem jako profilem. Přidává druhy úkol a kontakt, u Googlu Tasks a People API, a adaptivní dotazování pro kolekce bez pushe. Všechno jen pro čtení. Na konci se rozhraní adaptéru zmrazí jako v0.

Kritéria jsou z kapitoly 11.1 návrhu, rozepsaná tak, aby každé mělo test:

| Kritérium | Kde se dokazuje |
| --- | --- |
| stejná konformační sada prochází pro Google (falešný server) i DAV (falešný server a Radicale) | `cargo test -p musubi-testkit --test conformance`, job `conformance`, K9 |
| obecný CalDAV a CardDAV: události, VTODO, kontakty a skupiny kontaktů | konformační sada proti Radicale, K9 |
| iCloud: partition host, heslo pro aplikace, známé odchylky | scénáře profilu `icloud` proti falešnému DAV, K7; zpráva T11 |
| Google Tasks a People: úvodní čtení, inkrement, smazání, vypršený token | konformační sada proti falešnému Googlu, K6 a K9; zpráva T10 |
| adaptivní dotazování: meze intervalu, zpomalení v klidu, zrychlení při zájmu | testy enginu s `FakeProvider` a pevnými hodinami, K5 |
| `kill -9` během čtení DAV bez ztráty a duplicit | crash test proti falešnému DAV, K9 |
| živá kontrola Google Tasks a People | T10 před K6, K10 |
| živá kontrola iCloudu | T11 před K7, K10 |
| rozhraní adaptéru zmrazeno jako v0, až po živé kontrole | test `contract_freeze`, K11 po K10 (kapitola 3.8) |

Cíle latence z fáze 1 platí dál pro kalendáře Googlu. Pro DAV, Tasks a People je latence shora omezená intervalem dotazování (kapitola 7). U People navíc Google sám propisuje změny do delty se zpožděním „několika minut" (providers.md, O8), takže změna kontaktu se objeví nejdřív po tomto zpoždění plus intervalu. Plán to přiznává čísly, ne slibem (kapitola 11.2).

## 2. Workspace

Přibývají dva crates. Každý má jednu odpovědnost, kterou dnešní crates nemají.

| Crate | Odpovědnost | Závisí na (interně) |
| --- | --- | --- |
| `musubi-ical` (nový) | kodeky nad `calcard`: iCalendar VEVENT → `CalendarEvent`, VTODO → `CalendarTask`, vCard → `ContactCard` a `ContactGroup`; řetěz zón včetně vlastní VTIMEZONE; `kind_of(&Raw)` (levné rozpoznání druhu objektu bez parsování celého těla). Čisté funkce, bez I/O | `musubi-model` |
| `musubi-dav` (nový) | `Provider` pro CalDAV a CardDAV: HTTP klient, XML (`quick-xml`), zjišťování RFC 6764, delta přes `sync-collection` nebo ctag+etag, `multiget`, ochrana odchozích adres, profily `generic` a `icloud` jako data | `musubi-model`, `musubi-ical` |

Google Tasks a People zůstávají v `musubi-google`. Jsou to další kolekce téhož účtu Google: stejný OAuth klient, stejná obnova tokenu, stejný HTTP klient, omezovač i zjišťování. Samostatný crate by tohle všechno zdvojil nebo by musel záviset na `musubi-google`. Modul `musubi-google::tasks` a `musubi-google::people` s vlastními kodeky (`TasksCodec`, `PeopleCodec`) stačí.

Vrstva záplat (`musubi-ical::patch`) ve fázi 2 nevzniká. Potřebují ji až zápisy (fáze 3). Pravidla pro ni z [calcard.md](../research/phase0/calcard.md) platí dál a fáze 2 je nesmí porušit: žádné `to_string()` celého objektu a žádná cesta JSCalendar/JSContact → iCalendar/vCard v produkčním kódu.

Směr závislostí:

```
                              musubi-syncd (bin)
     ┌────────────┬───────────────┬────┴────────┬──────────────┐
     ▼            ▼               ▼             ▼              ▼
 musubi-engine  musubi-store-   musubi-google  musubi-dav   (musubi-testkit: jen dev)
   │     │      sqlite            │             │     │        │
   │     ▼        │               │             │     ▼        │
   │  musubi-     │               │             │  musubi-ical │
   │  recurrence  │               │             │     │        │
   ▼              ▼               ▼             ▼     ▼        ▼
 ──────────────────────────────── musubi-model ───────────────────
```

Tabulka `ALLOWED` v `crates/musubi-testkit/tests/dependency_direction.rs` po fázi 2:

| Crate | Smí záviset na |
| --- | --- |
| `musubi-model` | — |
| `musubi-recurrence` | — |
| `musubi-store-sqlite` | `musubi-model` |
| `musubi-google` | `musubi-model` |
| `musubi-ical` | `musubi-model` |
| `musubi-dav` | `musubi-model`, `musubi-ical` |
| `musubi-engine` | `musubi-model`, `musubi-recurrence` |
| `musubi-syncd` | `musubi-model`, `musubi-recurrence`, `musubi-store-sqlite`, `musubi-google`, `musubi-ical`, `musubi-dav`, `musubi-engine` |
| `musubi-testkit` | `musubi-model` |

`DEV_FORBIDDEN` dostane vedle `(musubi-engine, musubi-google)` také `(musubi-engine, musubi-dav)` a `(musubi-engine, musubi-ical)`. Engine zná jen traity a kanonické typy; kodeky dostává z registru (kapitola 3.6). Vlastní zóny (kapitola 3.7) engine vyhodnocuje z kanonického tvaru přes `jiff`, ne přes `musubi-ical`.

Pravidla:

- Tabulku i test mění ten kontrolní bod, který crate přidává (K0 přidá oba crates jako kostru). Bez toho test zastaví CI, protože nový člen workspace v tabulce chybí.
- Tabulka zůstává uzavřená: `musubi-dav` smí `musubi-ical` a ten smí jen `musubi-model`.
- `musubi-testkit` dál závisí jen na `musubi-model`. Falešný DAV server a harness Radicale mluví HTTP, ne Rustem adaptéru.
- `CONTRIBUTING.md` dostane oba crates do popisu vrstev.

Nové externí závislosti a proč:

| Závislost | Kde | Proč |
| --- | --- | --- |
| `calcard` `=0.3.x` (dnes 0.3.14 z 15. 9. 2026) | `musubi-ical` | rozhodnuto ve fázi 0; přesný pin, protože serializace normalizuje a změna patch verze může změnit chování |
| `quick-xml` (s `serialize`) | `musubi-dav` | WebDAV odpovědi; malé, bez C |
| žádný nový HTTP klient | `musubi-dav` | stejný `reqwest` (rustls, `ring`) jako `musubi-google` |

Licence obou nových závislostí ověřil K0 přes `cargo deny check`: `calcard` je Apache-2.0 OR MIT, `quick-xml` MIT. `calcard` přes `ahash` 0.8 přináší druhé verze `getrandom` (0.3) a `r-efi` (5); obě mají v `deny.toml` výjimku s důvodem. `calcard` se bere bez výchozí vlastnosti `jmap`, protože `musubi-ical` mapuje na vlastní profily JSCalendar a JSContact. DNS SRV z RFC 6764 se nedělá (kapitola 5.1), proto `hickory-resolver` nepřibývá.

## 3. Změny modelu a kontraktu adaptéru

Všechny změny v této kapitole dělá K0 v `musubi-model` naráz. Ostatní kontrolní body je jen implementují.

### 3.1 Nové druhy

`EntityKind` dostane `Task`, `Contact` a `ContactGroup` (je `#[non_exhaustive]`, takže změna je aditivní). Jména v datech: `task`, `contact`, `contact_group` (kapitola 2.7 návrhu). Každý druh má značku s `Kind`:

| Značka | `KIND` | `SCHEMA_VERSION` | `Canonical` |
| --- | --- | --- | --- |
| `Event` | `Event` | 2 (vlastní zóny, kapitola 3.7) | `CalendarEvent` |
| `Task` | `Task` | 1 | `CalendarTask` |
| `Contact` | `Contact` | 1 | `ContactCard` |
| `ContactGroup` | `ContactGroup` | 1 | `ContactGroupCard` |

**`CalendarTask`** je profil JSCalendar Task (RFC 8984, kapitola 5.2). Pole:

| Pole | Zdroj VTODO | Zdroj Google Tasks |
| --- | --- | --- |
| `uid`, `recurrence_id` | `UID`, `RECURRENCE-ID` | `id`, — |
| `title`, `description` | `SUMMARY`, `DESCRIPTION` | `title`, `notes` |
| `start`, `due`, `time_zone`, `show_without_time` | `DTSTART`, `DUE`, TZID, hodnota DATE | —, `due` (jen datum), —, `true` |
| `estimated_duration` | `DURATION` | — |
| `progress` (`needs-action`, `in-process`, `completed`, `failed`, `cancelled`) | `STATUS` | `status` (`needsAction`, `completed`) |
| `progress_updated`, `percent_complete` | `COMPLETED`, `PERCENT-COMPLETE` | `completed`, — |
| `hidden` (rozšíření mimo JSCalendar, výchozí `false`) | — | `hidden` |
| `priority` | `PRIORITY` | — |
| `related_to` (rodič) | `RELATED-TO;RELTYPE=PARENT` | `parent` |
| `recurrence_rules`, `recurrence_overrides`, `alerts`, `locations`, `keywords` | jako u události | — |
| `created`, `updated`, `sequence` | `CREATED`, `LAST-MODIFIED`, `SEQUENCE` | —, `updated`, — |

Pořadí Google úkolu (`position`), `links` a `assignmentInfo` zůstávají jen v surové vrstvě. Kanonický tvar je pohled, ne úplná kopie.

**`ContactCard`** je profil JSContact Card (RFC 9553) pro `kind` `individual`, `org` a `location`. Pole: `uid`, `kind`, `name` (složky a `full`), `nicknames`, `organizations`, `titles`, `emails`, `phones`, `addresses`, `online_services`, `links`, `notes`, `anniversaries` (narozeniny), `photos` (jen URI nebo značka „vloženo, `n` bajtů", bez bajtů), `updated`. Pořadí a preference položek (`pref`) se zachovají.

**`ContactGroupCard`** je JSContact Card s `kind: group` (jiné jméno než značka `ContactGroup`, aby se re-exporty v `lib.rs` nesrazily): `uid`, `name`, `members` (množina UID členů). Kodek vybírá druh podle obsahu: vCard 4 `KIND:group` nebo Apple `X-ADDRESSBOOKSERVER-KIND:group` je druh `ContactGroup`, jinak `Contact`. Členy u Applu nese `X-ADDRESSBOOKSERVER-MEMBER:urn:uuid:…`.

Fotky se v kanonickém tvaru neukládají. Vložená fotka zůstane v surové vrstvě. Úložiště fotek mimo databázi (kapitola 2.7 návrhu) je mimo rozsah (kapitola 11.3).

### 3.2 Druh objektu a kolekce

CalDAV kalendář může míchat VEVENT a VTODO (Radicale to dovolí; iCloud má zvlášť kolekce VEVENT a VTODO, potvrzeno T11). Adresář míchá kontakty a skupiny. Druh proto nese objekt, ne kolekce:

- `RemoteObject` dostane `kind: EntityKind`. Adaptér ho vyplní: Google podle kolekce, DAV přes `musubi_ical::kind_of`. Objekt bez podporovaného druhu (VJOURNAL, VFREEBUSY) adaptér přeskočí a zapíše do logu na úrovni `debug`.
- `RemoteCollection.kind` zůstává jako hlavní druh kolekce pro výpis kolekcí: kalendář je `Event`, kalendář jen s VTODO je `Task`, seznam úkolů Googlu je `Task`, adresář je `Contact`.
- Položka se ukládá s druhem objektu (`items.kind` a `entities.kind` už existují).

**Prostředek s více komponentami.** Jeden prostředek CalDAV (jedna adresa, jeden ETag) nese sérii i její výjimky: předlohu bez `RECURRENCE-ID` a k ní VEVENT nebo VTODO s `RECURRENCE-ID`. Google je posílá jako samostatné objekty spojené přes `RemoteObject.master`; DAV ne. Pravidla:

- Jeden prostředek je jedna položka a jeden `RemoteObject` s `master: None`. Surové tělo zůstane celé a bajtově stejné, jinak by zápis ve fázi 3 neměl co záplatovat.
- Výjimky kodek složí do `recurrence_overrides` předlohy jako `PatchObject` (rozdíl výjimky proti předloze, klíč = `RECURRENCE-ID` v zóně předlohy). Kanonický tvar to už umí (`CalendarEvent::recurrence_overrides`).
- Prostředek jen s výjimkami bez předlohy (pozvánka na jeden výskyt cizí série): kanonická událost vznikne z nejdřívější výjimky, s vyplněným `recurrence_id` a bez pravidel; další výjimky jdou do `recurrence_overrides` jako přidané výskyty (JSCalendar: klíč, který žádné pravidlo nevytvoří, je přidaný výskyt).
- Test v K2 (fixtures předloha + výjimky, jen výjimky) a v K5 (index výskytů ukáže posunutý výskyt na novém čase a zrušený výskyt neukáže).

### 3.3 Surový objekt a validátor

- `MediaType` dostane `Calendar` (`text/calendar`) a `VCard` (`text/vcard`). V databázi `calendar` a `vcard`.
- `Validator` u DAV je hodnota `getetag` beze změny, včetně uvozovek a případného `W/`. Porovnává se jen na rovnost. Silné ETag pro zápis s `If-Match` řeší fáze 3; slabý ETag tam znamená `conditional_update: false` pro tu kolekci. Vzor: `packages/provider-caldav/src/native-etag.ts` v Musubi.
- Server bez `getetag` (nebo s prázdným): validátor je `musubi:sha256:<hex>` z těla. Takový validátor nikdy nejde do `If-Match`; adaptér to pozná podle předpony. Cena: výpis bez ETagů neřekne, co se změnilo, takže každé čtení takové kolekce stáhne přes `multiget` všechna těla. Adaptivní dotazování pro ni při aktivním zájmu používá meze běžné úrovně (kapitola 7.2) a D2 ji měří zvlášť.
- Google Tasks a People: validátor je `etag` z JSON.
- `RemoteObject.raw` je u DAV přesné tělo z `calendar-data` nebo `address-data` po dekódování XML entit. Žádná normalizace konců řádků ani skládání.

### 3.4 Stránka změn: objekty bez těla

DAV vrací seznam změn (adresa a ETag) bez těla. Těla stahuje `multiget` a stahovat se mají jen ta, jejichž ETag se změnil. Rozhodnout to umí jen engine, protože jen on vidí uložené validátory.

`ChangePage` dostane pole `stubs: Vec<Stub>`, `Stub { key: RemoteKey, validator: Option<Validator> }`:

- Engine zjistí uložené validátory přes existující `TenantStore::items_by_remote`.
- Stejný validátor: klíč jde do `PageWrite::unchanged` (jako dnes u úplného čtení).
- Jiný nebo chybějící validátor, nebo nový klíč: engine je po dávkách `limits.max_batch` stáhne přes `Provider::fetch` a zapíše je jako `upserts` téže stránky, v jedné transakci s kurzorem stránky.
- `limits.max_batch` znamená jen „nejvíc odkazů v jednom volání `Provider::fetch`" (dokumentace pole to řekne). Jak adaptér volání dál dělí, je jeho věc: Google na dávky HTTP batch, DAV na jeden `multiget`. `None` znamená, že engine použije 100. Hodnoty: Google 1000 (beze změny), obecný DAV 50, iCloud 20 **(neověřeno; T11 bez dat)**.
- Objekt, který `fetch` nevrátí (smazaný mezi výpisem a stažením), se v té stránce nezapíše. U úplného čtení ho pak smaže nepřítomnost; u delty ho přinese další `sync-collection` jako odebraný.
- Kurzor stránky se uloží až po stažení všech jejích těl, takže pád mezi výpisem a stažením stránku zopakuje.

Google dál vrací jen `upserts`. Jeden kanál pro obě cesty (seznam ETagů u ctag+etag i výsledek `sync-collection` bez dat) je jednodušší než dvě varianty stránky.

### 3.5 Kurzor, schopnosti po kolekcích a pověření

**Kurzor zůstává neprůhledný** (`Cursor(Vec<u8>)`). Varianty jsou vnitřní věc adaptéru, kódované jako JSON s verzí:

| Adaptér | Varianty |
| --- | --- |
| DAV | `SyncToken { token }`; `Ctag { ctag }` (kolekce bez `sync-collection`); `Listing { since: Option<…> }` (rozpracované úplné čtení) |
| Google Tasks | `UpdatedMin { ts, page: Option<token> }` |
| Google People | `SyncToken { token, page: Option<token> }` |
| Google Calendar | beze změny |

**Delta a push po kolekcích.** Dnes jsou `delta` a `push` v `ProviderDescriptor` jednou hodnotou na poskytovatele. Google teď míchá kalendáře (sync token a webhook), úkoly (okno podle `updatedMin`, bez pushe) a kontakty (sync token, bez pushe). DAV to zjistí až u kolekce (`supported-report-set`). Proto:

- `DeltaSupport` a `PushSupport` se přesunou do `KindCapabilities` jako výchozí hodnoty druhu.
- `RemoteCollection` dostane `delta: Option<DeltaSupport>` a `push: Option<PushSupport>` (serde default `None` = výchozí hodnota druhu). DAV je vyplní při zjišťování.
- `collections.meta` je JSON, takže nová pole nepotřebují migraci SQL. Starý řádek se přečte s `None`.
- `Limits` dostane `max_concurrency_per_account: Option<u32>` (iCloud 2, obecný DAV 2 **(neověřeno)**, Google bez omezení). Engine ho vynucuje (kapitola 7.4).

**Pověření.** DAV používá Basic s heslem (u iCloudu heslo pro aplikace). OAuth pro DAV ve fázi 2 není.

- `AccountCx.token: SecretString` se nahradí `AccountCx.credential: Credential`, `enum Credential { Bearer(SecretString), Basic { username: String, password: SecretString } }`.
- `AccountTokens` zůstane jako varianta: `enum Credentials { OAuth(AccountTokens), Basic { username, password } }`, ale jen v paměti. `TokenVault::load` a `store` pracují s `Credentials` a zapečetí je do `accounts.tokens` (AES-256-GCM, AAD s tenantem a účtem) takto:
  - `OAuth` přesně ve formátu fáze 1 (`Plain { refresh, access, until }`, AAD `musubi-tokens-v1`), bez značky varianty. Migrace tak stávající účty Google nepřepisuje (kapitola 4.4);
  - `Basic` jako `{ username, password }` pod jiným AAD (`musubi-basic-v1`), takže ho žádná verze nesplete s OAuth;
  - kterou variantu číst, určí `accounts.provider` (`google` → OAuth, `dav` a `icloud` → Basic), ne obsah blobu.
- `Provider::refresh` se přesune do `trait TokenRefresh` a `Provider` dostane `fn oauth(&self) -> Option<&dyn TokenRefresh>` s výchozím `None`, stejně jako `push()`. DAV ho nemá. Engine u účtu bez `oauth()` nikdy neobnovuje; adaptér DAV mapuje `401` rovnou na `ReauthRequired`.
- Heslo se nikdy neloguje, nevrací přes API a v paměti je jen jako `SecretString`.

**Adresa účtu.** DAV účet potřebuje nesoukromý stav: adresu serveru, profil, principal, home sety, partition host. Ten patří k účtu, ne do zapečetěných tajemství:

- `AccountCx` dostane `endpoint: Option<Endpoint>`, `Endpoint { base: String, state: serde_json::Value }`. Google ho nemá.
- `Discovery` dostane `endpoint: Option<Endpoint>`: adaptér vrátí aktualizovaný stav (nalezený principal a home sety) a engine ho uloží (`ControlStore::set_endpoint`).
- `SyncError` dostane `Rediscover`: kolekce nebo principal vrátí `404`, nebo přesměruje na jinou adresu uvnitř povolených originů účtu (kapitola 5.5). Engine zařadí `Discover` účtu a úlohu kolekce odloží za něj: úloha se odloží o 15 minut bez započítání pokusu (zůstává tak úlohou dotazování kolekce, i když zjišťování selže) a úspěšné zjišťování zařadí `Sync` každé kolekce, kterou vypíše, i této (sloučí se s odloženou úlohou, platí dřívější `due`). Kolekce si o zjišťování řekne nejvýš jednou za 15 minut; když ji zjišťování od té doby znovu vypsalo a čtení dál hlásí `Rediscover` (zastaralý seznam, posun oprávnění), je to přechodná chyba s počítaným odkladem, ne další zjišťování. Přesměrování mimo povolené originy je `ReauthRequired` s důvodem `endpoint_moved`, ne nové zjišťování. `SyncError::ReauthRequired` proto dostane pole `reason: ReauthReason`, `enum ReauthReason { Rejected, EndpointMoved }` (`Rejected`: poskytovatel odmítl pověření, jako ve fázi 1).
- `Discovery` dostane `unauthorized: Vec<EntityKind>`: druhy, ke kterým účet nemá oprávnění (Google bez scope pro Tasks nebo People, kapitola 6.1). Kolekce těchto druhů se nemažou. Engine seznam uloží do `accounts.missing` (kapitola 4.3), odkud ho čte pohled na účet.
- `Discovery` dostane `incomplete: Vec<EntityKind>` (doplněno v K8): druhy, jejichž výpis v tomto kole selhal (Google: zkouška Tasks nebo People vrátila `429`, `5xx`, `401` nebo jiné `403`). Úplnost se posuzuje po druzích: kolekce neúplného druhu se nemažou a jeho uložený stav v `accounts.missing` zůstane; každý druh mimo `incomplete` je úplný, takže smazaný kalendář zmizí, i když zkouška Tasks dál selhává. Engine uloží `accounts.missing = unauthorized ∪ (dosavadní missing ∩ incomplete)`. Druh v obou seznamech se bere jako neoprávněný. Je-li nějaký druh neúplný (a ne neoprávněný), další `Discover` přijde za 15 minut, ne za `rediscover_every`; opětovný souhlas zařadí `Discover` hned (`Engine::discovery`). `SyncError::PartialDiscovery` zůstává pro výpis, který selhal tak, že žádný druh není úplný (Google: `calendarList` selže na další stránce); i po něm přijde další `Discover` za 15 minut.
- `SyncError` dostane `MissingScope { kind }`: `changes()` nebo `fetch()` narazily na chybějící oprávnění k druhu (Google `403` s `insufficientPermissions` nebo `ACCESS_TOKEN_SCOPE_INSUFFICIENT`, kapitola 6.1), třeba proto, že ho uživatel mezitím odebral. Engine kolekci označí chybou `missing_scope`, nezkouší ji znovu a zařadí `Discover`, který `accounts.missing` doplní. Není to `Unauthorized`: obnova tokenu nepomůže.
- **Zrušení `missing_scope`:** úplné zjišťování (ne `PartialDiscovery`), jehož `unauthorized` ani `incomplete` druh neobsahuje (typicky po opětovném souhlasu), zruší `missing_scope` u kolekcí toho druhu, odebere druh z `accounts.missing` a zařadí jejich `Sync` s `due = now`. Jinak by kolekce po opětovném souhlasu zůstala mrtvá. Zruší ho jen tehdy, když se stav oprávnění opravdu změnil (druh byl v `accounts.missing`), nebo když je chyba starší než 15 minut. Jinak kolekce zůstane odstavená: poskytovatel, jehož zjišťování druh povolí a `changes()` ho dál odmítá, by jinak točil smyčku odstavení, zjišťování a čtení bez odkladu.

### 3.6 Engine pro víc poskytovatelů a druhů

Dnes je `Engine<S: Storage, C: Codec<Event>>` s jedním poskytovatelem. Fáze 2:

- `Engine<S: Storage>` dostane registr `Providers`: `ProviderId` → `Arc<dyn Provider>` a kodeky po druzích.
- Kodeky zůstávají typované, bez mazání typů: `struct Codecs { event: Option<DecodeFn<Event>>, task: Option<DecodeFn<Task>>, contact: Option<DecodeFn<Contact>>, contact_group: Option<DecodeFn<ContactGroup>> }`, kde `DecodeFn<K> { mapping_version: u32, decode: fn(&Raw) -> Decoded<K::Canonical> }` a `DecodeFn::of::<C: Codec<K>>()`.
- Objekt druhu, pro který poskytovatel kodek nemá, se uloží jen surově (`canonical: None`), jako `Decoded::Unsupported`.
- Index výskytů počítá engine jen pro `Event`. Úkoly a kontakty výskyty nemají (kapitola 4.2).
- `ProviderId` účtu vybírá instanci: `google`, `dav` a `icloud`. `dav` a `icloud` jsou dvě instance `musubi-dav` s různým profilem. Engine nikde nevětví podle `ProviderId`; test v K5 to hlídá tím, že pouští stejné testy se dvěma `FakeProvider` s různým popisem.
- Engine musí přijmout `Pass::Full` i od proudu, který začal s kurzorem delty: kolekce s ctag+etag při změně ctag vypíše celou kolekci a nepřítomnost znamená smazání.

### 3.7 Zóny

Řetěz pro TZID v iCalendaru (`musubi-ical::tz`), v tomto pořadí:

1. IANA jméno (přímo v `jiff` tzdb);
2. `X-LIC-LOCATION` v VTIMEZONE;
3. Windows jméno přes mapu CLDR (přibalená data, pin verze CLDR);
4. známé předpony (`/mozilla.org/…/`, `/softwarestudio.org/…/`) uříznuté na IANA jméno;
5. vlastní VTIMEZONE převedená na pravidlo POSIX TZ (`jiff` ho umí vyhodnotit), pokud má nejvýš jedno pravidlo STANDARD a jedno DAYLIGHT s `RRULE` tvaru `FREQ=YEARLY;BYMONTH=…;BYDAY=…`;
6. jinak zóna zůstane nevyřešená (níže).

Kanonická událost (i úkol) s vlastní zónou nese `time_zone: "/<TZID>"` a novou mapu `time_zones: { "/<TZID>": "<POSIX TZ>" }` (JSCalendar `timeZones`, zjednodušeně na řetězec POSIX). Proto `Event::SCHEMA_VERSION` = 2; zvýší ho až K5 spolu s dekodérem, který `time_zones` plní, a s přepočtem (kapitola 10, bod 1). Dřívější zvýšení by engine (`ingest::prepare` porovnává verzi schématu) donutilo přepsat a zažurnálovat každou uloženou událost. Google zóny nemění; uložené položky Googlu se přepočtou jednorázově (kapitola 10, bod 1) a jejich kanonický tvar se nezmění, takže žurnál nic nedostane.

**Engine musí zónu umět vyhodnotit.** Dnes `musubi-engine` (`ingest.rs`, `event_zone` → `musubi_recurrence::resolve_tzid`) zná jen jména IANA a jména s předponou; cokoli jiného indexuje jako plovoucí čas s varováním. To je přesně tichý špatný čas, kterému se kapitola vyhýbá. K5 proto změní `event_zone`:

- `time_zone` začínající `/` se hledá v `time_zones` a sestaví přes `jiff::tz::TimeZone::posix`. `musubi-recurrence` se nemění, protože už bere `jiff::tz::TimeZone`;
- zóna, kterou nejde vyřešit (krok 6, nebo `/TZID` bez záznamu v `time_zones`), se už neindexuje jako plovoucí. Položka nedostane řádky výskytů a `range` ji vrátí v `RangePage::unindexed`, stejně jako sérii s `TooExpensive` (fáze 1, K5). Kanonický tvar i surová vrstva zůstanou čitelné.
- `unindexed` dnes plní jen `SeriesSpan` a `ingest.rs::occurrences` ho staví jen pro opakované události (`single()` nikdy; série potřebuje zónu už pro `recurrence_id` prvního výskytu). Bez změny by jednorázová událost s nevyřešenou zónou z `range` tiše zmizela. K5 proto při nevyřešené zóně vrátí `SeriesSpan` u jednorázové i opakované události (a u výjimky s `master`) a nevolá `single()` ani `recurrence_id`. Čas začátku je stěnový čas `start` brán jako UTC (`w`), rozšířený o 14 h na obě strany jako plovoucí výskyty v `range` (`FLOAT_WIDEN`):
  - opakovaná: `SeriesSpan { first: w − 14 h, last: None, indexed_until: first }`;
  - jednorázová: totéž, ale `last: Some(w + duration + 14 h)`, aby se hlásila jen v oknech, která ji mohou obsahovat, ne v každém dotazu navždy.
- `ingest::extension` (rozšiřování indexu, `extend_index`) bere takové položky také (`indexed_until` < horizont). Pro nevyřešenou zónu musí vrátit chybu, ne řádky plovoucího času; položka tak zůstane v `unindexed`, stejně jako dnes série `TooExpensive`.

Sjednocení dosavadních tvrzení o neznámé VTIMEZONE: calcard ji při rozbalení bere jako UTC ([calcard.md](../research/phase0/calcard.md), bod 2), korpus crate `rrule` jako plovoucí čas ([recurrence.md](../research/phase0/recurrence.md)) a dnešní engine také jako plovoucí čas. Fáze 2 nepoužije ani jedno: rozbalení calcardu se nevolá vůbec a nevyřešená zóna je „neindexováno", nahlas.

### 3.8 Co znamená „zmrazeno jako v0“

Kontrakt v0 tvoří veřejné položky těchto modulů `musubi-model`: `provider`, `capability`, `remote`, `kind`, `error` (`SyncError`), `id`, `time` a kanonické typy (`event`, `task`, `contact`). Tedy traity `Provider`, `PushSource`, `TokenRefresh`, `Codec` a vše, co v nich je. `store`, `control`, `journal` a `placement` do kontraktu adaptéru nepatří: jsou to rozhraní mezi enginem a úložištěm uvnitř workspace.

- Zmrazení nastane v K11: až oba adaptéry projdou stejnou sadou (K9) **a** živá kontrola K10 proti Googlu i iCloudu projde. Ne dřív, protože živé odchylky by jinak skončily jako lámající změna hned po zmrazení (kapitola 6.3 návrhu).
- Bez testovacího účtu iCloud (otevřená otázka 1) se v0 zmrazí jen pro to, co bylo živě ověřené: `docs/contract/v0.md` výslovně uvede, že profil `icloud` je ověřený jen proti falešnému serveru. Profil je data v `musubi-dav`, takže jeho pozdější oprava kontrakt nemění.
- `docs/contract/v0.md` popíše kontrakt slovy a nese SHA-256 normalizovaného textu těch souborů (bez komentářů a prázdných řádků). Test `crates/musubi-testkit/tests/contract_freeze.rs` hash spočítá a porovná. Každá změna kontraktu tak musí v tomtéž PR upravit `v0.md`.
- **Aby aditivní změna byla opravdu aditivní**, K0 označí v hashovaných modulech `#[non_exhaustive]` všechny veřejné výčty (dnes ho má jen `EntityKind` a `ClientIdCharset`; chybí třeba u `DeltaSupport`, `PushSupport`, `Access`, `Pass`, `Start`, `SyncError`, `Decoded`) i struktury (`Discovery`, `RemoteCollection`, `RemoteObject`, `ChangePage`, `Stub`, `Endpoint`, `FetchHint`, `Subscription`, `AccountCx`, `ProviderDescriptor`, `KindCapabilities`, `Limits`, kanonické typy). Výjimkou jsou newtypy (`Validator`, `Cursor`, `RemoteKey`, identifikátory). Struktura s `#[non_exhaustive]` nejde mimo `musubi-model` sestavit literálem ani `..Default::default()`, proto dostane konstruktor `new(…)` s povinnými poli (nebo `Default`) a volitelná pole adaptér nastaví přiřazením (`let mut c = RemoteCollection::new(key, kind); c.delta = Some(…);`). Engine u výčtů potřebuje větev `_`.
- **Aditivní změna** (nová varianta výčtu, nové pole se serde default, nová metoda traitu s výchozí implementací) je v0.x: záznam do `docs/contract/v0.md` s důvodem a nový hash.
- **Lámající změna** (změna signatury, odebrání, změna významu) znamená v1: nový soubor `docs/contract/v1.md`, všechny adaptéry upravené v tomtéž PR a celá konformační sada zelená. Před vydáním 1.0 je to dovolené, ale nikdy potichu.
- Zápisy fáze 3 přijdou aditivně (kapitola 3.9), takže v0 nezlomí. `Codec::encode`, `project` a `lift` ale `Codec` rozšíří o metody bez výchozí implementace; fáze 3 je proto přidá jako samostatný trait (`CodecWrite<K>: Codec<K>`), aby zůstala v0.x.

### 3.9 Tvar zápisů pro fázi 3 (jen návrh, nic se neimplementuje)

Fáze 2 jen hlídá, aby čtecí kontrakt nesl, co zápisy potřebují: validátor beze změny (pro `If-Match`), surový objekt (pro záplatu), `conditional_update`, `conditional_delete` a `client_id` v `KindCapabilities`.

Tvar zápisů už určuje návrh (kapitola 6.1: `apply(cx, &Delivery) -> ApplyOutcome` s výsledky `Applied | Conflict | Rejected | Uncertain`, `locate` po nejistém výsledku, `Codec::encode`, `project`, `lift`) a dokumentace `musubi-model/src/provider.rs` (samostatný trait `ProviderWrite: Provider` s `apply` a `locate`, bez metod, které by ve fázi 2 jen panikařily). Fáze 2 k tomu nic nového nenavrhuje. Jediné, co v0 musí unést: engine drží `Arc<dyn Provider>`, takže fáze 3 přidá do `Provider` výchozí metodu `fn writer(&self) -> Option<&dyn ProviderWrite> { None }` (stejný vzor jako `push()` a `oauth()`), což je aditivní změna v0.x.

### 3.10 Drobnosti kontraktu z fáze 1

- Dokumentace `PushSource::subscribe` doplní: `RateLimited`, `ReauthRequired` a `Unauthorized` (a trvalé odmítnutí `Permanent`) znamenají „kanál nevznikl"; engine pak čekající řádek smaže. `Transient` znamená „nevím". Každá jiná varianta (`Rediscover`, `MissingScope`, `CursorExpired`, `PartialDiscovery`, …) se bere jako `Transient`: kanál může existovat. Engine se tak už chová (K9 fáze 1), jen to kontrakt neříkal.

## 4. Úložiště

### 4.1 Tenant: `MAIN_V2`

Jedna nová migrace v `MAIN_MIGRATIONS`, líná při otevření jako dosud:

```sql
ALTER TABLE collections ADD COLUMN push_resource TEXT;
CREATE INDEX entities_kind ON entities(kind, id) WHERE tombstone = 0;
```

- `collections.push_resource`: Google `resourceId` kalendáře. Engine ho zapíše po prvním úspěšném `subscribe` a při výměně kanálu ho nemaže (všechny kanály kalendáře mají stejné `resourceId`, živě ověřeno 12. 11. 2026). Slouží k zastavení čekajícího kanálu, když otevřený kanál téže kolekce neexistuje (kapitola 10, bod 3).
  - **Mez:** pád během úplně prvního `subscribe` kolekce nechá kanál, jehož `resourceId` ještě nikde není. Ten nejde zastavit; Google ho ukončí vypršením (nejvýš TTL, které engine při `subscribe` žádá) a webhook jeho oznámení odmítne jako neznámý kanál. Zbude jen pár zbytečných oznámení.
  - **Pořadí při mazání:** `push_resource` je v `main.db` tenanta, kanály v `control.db`. `delete_account` i `delete_tenant` proto nejdřív přečtou `push_resource` dotčených kolekcí, zastaví kanály u Googlu (otevřené i čekající), pak smažou řádky kanálů v `control.db` a až nakonec kolekce a soubor tenanta. Pád uprostřed nechá kanál nanejvýš do vypršení, nikdy kolekci bez možnosti kanál zastavit dřív, než se kanály smažou.
- `entities_kind`: výpis entit jednoho druhu bez časového okna.

Nové operace `TenantStore`:

| Operace | Co dělá |
| --- | --- |
| `list_entities(kind, collections, after: Option<EntityId>, limit, inc: Include)` | živé entity druhu s umístěním v daných kolekcích, po `id`, stránkovaně (keyset). S `inc.placements` i umístění; `inc.raw` se u entit ignoruje. Pro úkoly a kontakty |
| `stale_items(kind, collections, schema_version, mapping_version, after, limit)` | živé položky druhu v daných kolekcích s jinou verzí schématu nebo mapování; pro přepočet (kapitola 10, bod 1). Verze mapování jsou po poskytovatelích, proto se volá s kolekcemi jednoho poskytovatele |
| `redecoded(provider, kind)` / `set_redecoded(provider, kind, schema, mapping)` | verze schématu a mapování, po kterých přepočet druhu u poskytovatele doběhl (`None`, pokud nikdy); zápis až po poslední úspěšné stránce |
| `redecode(col, items: &[ItemWrite])` | zapíše nový kanonický tvar a verze položek jedné kolekce bez nového surového těla; žurnál jen u položek, kde se kanonický tvar změnil |
| `set_push_resource(col, resource: &str)` | zapíše `collections.push_resource` (nahradí hodnotu; `NotFound` bez kolekce); čte se z `CollectionState.push_resource`, smaže ho jen `purge_collection` |

Dva celočíselné řádky tabulky `meta`, `mapping:<provider>:<kind>:schema` a `mapping:<provider>:<kind>:mapping` (verze schématu a mapování, po kterých přepočet doběhl; zapisují se v jedné transakci přes `set_redecoded`, čtou přes `redecoded`), zajistí, že se přepočet spustí jednou. Bez nové tabulky a bez migrace.

### 4.2 Výskyty

- **Úkoly:** mají index výskytů a rozsah jako události (kapitola 12, K12).
- **Kontakty a skupiny:** výskyty nemají a mít nebudou.
- Indexy kontaktů podle e-mailu, telefonu a předpony jména (kapitola 2.7 návrhu) ve fázi 2 nevznikají. Čtecí API je nepotřebuje; přijdou s vyhledáváním (kapitola 11.3).

### 4.3 `control.db`: verze schématu a migrace

Dnes `CONTROL` používá `CREATE TABLE IF NOT EXISTS` a jednorázové `migrate_control`. Verze chybí, takže starší binárka by novější soubor otevřela a poškodila. Fáze 2:

- `meta` dostane klíč `schema`. `CONTROL_MIGRATIONS[i]` vede z verze `i` na `i + 1`, stejný `migrate` jako u tenanta.
- Soubor bez klíče `schema` je verze 1, pokud má jakoukoli tabulku (i soubor jen se starou tabulkou `channels`): projde dnešním `CONTROL` a opravou kanálů (`fix_channels`, dřív `migrate_control`) a dostane `schema = 1`. Prázdný soubor dostane rovnou poslední verzi.
- Verze 2: `ALTER TABLE accounts ADD COLUMN endpoint TEXT` (JSON `Endpoint`, kapitola 3.5) a `ALTER TABLE accounts ADD COLUMN missing TEXT` (JSON pole druhů bez oprávnění, kapitola 6.1). Jen přidané sloupce s `NULL`, žádná změna existujících.
- Soubor s vyšší verzí, než binárka zná, je `SchemaTooNew`. `serve` skončí s chybou a soubor nezmění.

Nové operace `ControlStore`: `set_endpoint(account, &Endpoint)`, `endpoint(account)`, `set_missing(account, &[EntityKind])`, `missing(account)`. `TokenVault` pracuje s `Credentials` (kapitola 3.5).

### 4.4 Přechod na fázi 2 a návrat

- **Před přechodem záloha.** Postup v provozní dokumentaci: `musubi-syncd backup` binárkou fáze 1 (záloha už obsahuje `control.db` i tenanty), pak teprve nová binárka.
- **Návrat na fázi 1 je obnova ze zálohy.** Binárka fáze 1 tenanta s `MAIN_V2` odmítne (`SchemaTooNew` z migrací tenanta), takže bez obnovy nečte nic. Změny od zálohy se po obnově dočtou od poskytovatele znovu.
- **Neobnovený `control.db` fáze 2 binárka fáze 1 spouštět nesmí.** Nemá pro něj strážce verze (`CREATE TABLE IF NOT EXISTS`), soubor otevře a engine fáze 1 má jediného poskytovatele (`Arc<dyn Provider>`) a `accounts.provider` nečte: na účty DAV by pustil Google s blobem Basic. Proto návrat je vždy obnova celé zálohy včetně `control.db`, nikdy jen výměna binárky. Formát blobů OAuth fáze 1 (kapitola 3.5) a test čtenáře fáze 1 nejsou cesta návratu; hlídají jen, že fáze 2 nemění data účtů Google, která už existují.
- **Test v K1:** test drží kopii DDL `CONTROL` a struktury `Plain` z fáze 1 (commit `b2e7758`) a ověří, že migrace na verzi 2 nezměnila řádky a bloby účtů Google (čtení dotazy fáze 1 a otevření blobu kódem fáze 1).

## 5. DAV: zjišťování, delta, iCloud, pověření

### 5.1 Zjišťování

Postup podle RFC 6764 kapitola 5, RFC 4791 a RFC 6352. Zvlášť pro CalDAV a CardDAV, protože iCloud má pro každé jiný host:

1. **Výchozí adresa.** Profil `icloud`: `https://caldav.icloud.com/` a `https://contacts.icloud.com/`. Profil `generic`: `server_url` od uživatele pro obojí, nebo zvlášť `caldav_url` a `carddav_url`, když server má CalDAV a CardDAV na různých hostech (kapitola 5.5).
2. **Well-known.** Má-li adresa prázdnou cestu, `PROPFIND` na `/.well-known/caldav` (`/.well-known/carddav`) s přesměrováním podle pravidel kapitoly 5.5. Bez well-known se použije adresa sama.
3. **Principal.** `PROPFIND` hloubka 0 na `DAV:current-user-principal`. Záloha: `DAV:principal-URL`, pak adresa sama.
4. **Home sety.** `PROPFIND` hloubka 0 na principal: `C:calendar-home-set`, `CR:addressbook-home-set`. Host z odpovědi (iCloud partition host `pNN-caldav.icloud.com`) se uloží do `Endpoint.state`.
5. **Kolekce.** `PROPFIND` hloubka 1 na každý home set: `resourcetype`, `displayname`, `C:supported-calendar-component-set`, `D:supported-report-set`, `CS:getctag`, `D:sync-token`, `D:current-user-privilege-set`, `C:calendar-timezone`.

Pravidla:

- Kolekce je `calendar` nebo `addressbook` z `resourcetype`. Schedule inbox a outbox, notifikace a odběry (`CS:subscribed`) se přeskočí.
- Druh kalendáře podle `supported-calendar-component-set`: obsahuje VEVENT → `Event`; jen VTODO → `Task`; nic z toho → přeskočit. Chybí-li vlastnost, `Event` (RFC 4791: chybějící = všechny komponenty).
- Delta kolekce: `sync-collection` v `supported-report-set` → `SyncToken`; jinak `getctag` → `CtagEtag`; jinak `None` (každé čtení je výpis ETagů).
- Přístup z `current-user-privilege-set`: `write-content` nebo `write` → `Writer`, jinak `Reader`. Kolekce bez vlastnosti pod vlastním home setem je `Owner` (kapitola 2.6 návrhu; iCloud vlastnost podle T11 hlásí).
- Klíč kolekce (`RemoteKey`) je absolutní cesta kolekce. Klíč objektu je absolutní cesta objektu. Host do klíče nepatří; je v `Endpoint`.
- Subjekt účtu je normalizované URL principalu CalDAV; účet bez CalDAV (jen `carddav_url`) má subjekt z principalu CardDAV. Dva účty se stejným subjektem téhož tenanta jsou stejný účet (`UNIQUE(tenant, provider, subject)`).
- iCloud a obecný DAV s oddělenými `caldav_url` a `carddav_url` mají dva principaly na dvou hostech. Oba (normalizované) se uloží do `Endpoint.state` jako `principals: { caldav?, carddav? }`; subjekt je jen jeden z nich, ale opětovné připojení kontroluje oba (kapitola 5.5).
- DNS SRV (`_caldavs._tcp`) se nedělá. Uživatel zadá adresu serveru; well-known na ní stačí pro běžné servery **(neověřeno pro všechny)**.

### 5.2 Delta

| Start | Kolekce s `sync-collection` | Kolekce s ctag | Bez obojího |
| --- | --- | --- | --- |
| `Window` (první dojem, jen události) | `calendar-query` s `time-range` kolem dneška, `getetag` a `calendar-data`; stránky `Pass::Window` | stejně | stejně |
| `Full` | `sync-collection` s prázdným tokenem, jen `getetag` → `stubs`, `Pass::Full`; poslední stránka nese nový token | `getctag` hloubka 0, pak `PROPFIND` hloubka 1 s `getetag` → `stubs`, `Pass::Full`; kurzor `Ctag` nese ctag přečtený **před** výpisem, takže změna během výpisu se ukáže při další kontrole | `PROPFIND` hloubka 1 s `getetag` → `stubs`, `Pass::Full` |
| delta s kurzorem | `sync-collection` s tokenem → `stubs` změněných a `removals` (odpověď se stavem `404`), `Pass::Delta` | `getctag` hloubka 0: stejný → jedna prázdná poslední stránka (levná kontrola, jeden požadavek); jiný → výpis ETagů jako u `Full` | výpis ETagů jako u `Full` |

- Stránkování: Radicale vrací celý výsledek najednou, iCloud může výsledek zkrátit **(neověřeno; T11 `507` neviděla)**. Zkrácení podle RFC 6578 kapitola 3.6 není stav HTTP: odpověď je `207 Multi-Status` a uvnitř ní je `D:response` pro adresu kolekce se stavem `507` (a případně `D:number-of-matches-within-limits`). Adaptér dělí výsledek na stránky `max_page_size`. Zkrácená odpověď znamená stránku, která není poslední, a pokračování s tokenem z téže odpovědi.
- Rozpracované úplné čtení po pádu začne výpis znovu. Už uložené objekty se vrátí jako `stubs` se stejným validátorem, takže stojí jen výpis, ne nové stažení.
- `multiget`: `C:calendar-multiget` nebo `CR:addressbook-multiget`; jedno volání `fetch` je jeden `multiget` o nejvýš `limits.max_batch` adresách (kapitola 3.4; kapitola 2.6 návrhu říká „v desítkách"). Za smazaný platí jen objekt s odpovědí `404` nebo `410`; jiný stav u jednoho hrefu je chyba volání a href bez odpovědi adaptér přečte přes `GET`. Radicale 3.9.0 na chybějící href odpovídá `404` (změřeno), iCloud změřený není.
- Okno prvního dojmu je jen u kalendářů s `Event`. Úkoly a kontakty začínají rovnou `Full`.

### 5.3 Neplatný token a chyby

| Odpověď | `SyncError` |
| --- | --- |
| `403` nebo `409` s `DAV:valid-sync-token` (Radicale vrací `403`) | `CursorExpired` → úplné čtení, smazání nepřítomností až po něm |
| `207` s `D:response` kolekce ve stavu `507` u `sync-collection` | není chyba: stránka s `last: false` |
| `401` | `ReauthRequired` (Basic nemá obnovu) |
| `405` nebo `501` na `REPORT sync-collection` | kolekce přejde na nižší úroveň delty (`SyncToken` → `CtagEtag` → `None`), viz níže |
| `403` bez podmínky `valid-sync-token` | `Permanent` (bez sestupu: holé `403` je spíš oprávnění než chybějící report) |
| `404` kolekce, `301`/`308` na jinou adresu v povolených originech | `Rediscover` |
| `301`/`302`/`307`/`308` mimo povolené originy | `ReauthRequired` s důvodem `endpoint_moved` (kapitola 5.5) |
| `429`, `503` s `Retry-After` | `RateLimited { retry_after }` |
| jiné `5xx`, timeout, chyba sítě | `Transient` |
| nečitelné XML | `Permanent` |

Sestup delty se ukládá trvale do `Endpoint.state` účtu (`delta_override: { <klíč kolekce>: "CtagEtag" | "None" }`). Zjišťování ho použije místo `supported-report-set`; jinak by další zjišťování report znovu nahlásilo a kolekce by mezi úrovněmi kmitala. Sestup se zruší jen novým připojením účtu.

### 5.4 Profil iCloud

Profil je data v `musubi-dav::profile`, ne větvení kódu:

| Vlastnost | `generic` | `icloud` |
| --- | --- | --- |
| výchozí adresy | od uživatele | `caldav.icloud.com`, `contacts.icloud.com` |
| povolené originy (kam smí jít heslo) | originy `server_url` (nebo `caldav_url` a `carddav_url`) a originy, které uživatel při připojení výslovně potvrdil (kapitola 5.5); pevné od připojení | `^(caldav\|p[0-9]+-caldav)\.icloud\.com$`, `^(contacts\|p[0-9]+-contacts)\.icloud\.com$`; jen `https`, port 443 (výslovný `:443` i bez portu) |
| objekt na jiném originu než jeho kolekce | odmítnout | odmítnout (vzor `isIcloudPersonalContentDestination` v Musubi) |
| souběžnost na účet | 2 | 2 (kapitola 2.6 návrhu, I5) |
| `multiget` dávka | 50 | 20 **(neověřeno; T11 bez dat)** |
| oprávnění kolekce | z `current-user-privilege-set` | z `current-user-privilege-set` (T11); kalendáře a adresář `write` → `Writer` |
| VTODO | ano | ano, kolekce jen s VTODO na CalDAV jako u obecného profilu (K13a). Připomínky od iOS 13 jsou mimo CalDAV (kapitola 2.6 návrhu). Seznam „Reminders ⚠️“, který po nich zůstane, se synchronizuje jako každý jiný kalendář úkolů; podle lokalizovaného názvu se nic neskrývá. Existující účty dostanou kalendáře úkolů při příštím plánovaném objevování (`rediscover_every`, výchozí 6 h), bez migrace |
| vCard | 3.0 i 4.0 | 3.0 |
| `sync-collection` u CardDAV | z `supported-report-set` | z `supported-report-set`; potvrzeno T11. Neplatný token: CalDAV `403`, CardDAV `412` (oba `D:valid-sync-token`) → `CursorExpired`. První čtení vrací i kolekci samotnou se `200` (CalDAV s lomítkem, CardDAV bez); ta není objekt. `addressbook-multiget` s adresou kolekce selže celý `400` |
| `503` dávky | běžné zpomalení | běžné zpomalení; I5 |

Heslo pro aplikace: iCloud přijme Basic jen s heslem pro aplikace (účet s 2FA). Změna hesla Apple ID všechna hesla pro aplikace zneplatní (I6). `401` proto znamená výzvu uživateli, ne opakování. Profil přidá do chyby účtu text „vytvořte nové heslo pro aplikace".

Předání z K7 do `musubi-syncd` (hotovo v doplňku K8, živě ověří K10): `SyncError::ReauthRequired` nese jen důvod, proto text dává `musubi_dav::Profile::reauth_hint()` a syncd ho přikládá jako pole `hint` k chybě `unauthorized` při připojení i k pohledu na účet ve stavu `ReauthRequired` (ne po `endpoint_moved`, ten se hesla netýká). Syncd registruje instanci `icloud` jako `DavProvider::with_profile(…, Profile::Icloud)` a účet profilu `icloud` připojuje jen přes `DavSetup::icloud()` (pevné originy iCloudu); `POST /v1/accounts/dav` s profilem `icloud` a jakoukoli adresou (`server_url`, `caldav_url`, `carddav_url`, `allow_origins`) vrátí `400` a nic neuloží. Jen pro testy nahradí vstupní adresy a povolené originy iCloudu volba `dav.icloud_test_entries` (`{ "caldav", "carddav", "allow_origins"? }`, vyžaduje `dav.allow_private`, při startu varuje); z API se nikdy nečte a zbytek profilu zůstává.

Odchylky z I2 (iCloud ignoruje `SCHEDULE-AGENT=CLIENT`, `412` na zastaralý `If-Match`, přepis vlastních adres na cestu principalu s `EMAIL=`) a z K13b (prohozené `If-Match: *` a `If-None-Match: *`, takže `If-None-Match: *` existující prostředek přepíše; `DELETE` kalendáře nesmaže členy; `VTIMEZONE` po `PUT` nahrazená vlastní, [live-k13.md](../research/phase2/live-k13.md)) jsou zápisové. Fáze 2 je jen zaznamená do profilu jako fakta pro fázi 3.

### 5.5 Pověření a připojení účtu

- `POST /v1/accounts/dav` (rozsah správa účtů): `{ "profile": "icloud" | "generic", "server_url"?: string, "caldav_url"?: string, "carddav_url"?: string, "allow_origins"?: [string], "username": string, "password": string, "account"?: id }`. Pro `generic` je povinné `server_url`, nebo aspoň jedno z `caldav_url` a `carddav_url`; pro `icloud` jsou všechny adresy zakázané.
- `musubi-syncd` spustí zjišťování synchronně (timeout 20 s). Teprve když projde, zapečetí pověření do `accounts.tokens` a uloží `Endpoint` včetně povolených originů. Neúspěch vrátí `400` s důvodem (`unauthorized`, `not_dav`, `blocked_address`, `cross_origin_redirect`, `subject_mismatch`, `timeout`) a nic neuloží.
- Odpověď a pohled na účet nikdy nevrací heslo. Pohled na účet ukazuje profil, adresy serveru, povolené originy a uživatelské jméno.

**Heslo jde jen na povolené originy.** Basic posílá heslo v každém požadavku, takže každé přesměrování je místo, kde může uniknout:

- Povolené originy (schéma, host, port) se určí při připojení a uloží do `Endpoint`: originy zadaných adres a originy z `allow_origins`. U `icloud` platí pevné vzory z profilu. Později se už nemění, jen novým připojením.
- Originy i URL principalu se porovnávají **normalizované**: schéma a host malými písmeny, výchozí port schématu (443 pro `https`, 80 pro `http`) je totéž jako žádný port. Home sety iCloudu často nesou výslovné `:443` (`https://p52-caldav.icloud.com:443/…`), potvrzeno T11; bez normalizace by je ochrana odmítla a subjekt by se lišil podle toho, kudy zjišťování přišlo.
- HTTP klient přesměrování nesleduje sám. Adaptér každé přesměrování zkontroluje: cíl v povolených originech → pokračuje s hlavičkou `Authorization`; cíl mimo ně → požadavek se nepošle vůbec (ani bez hesla). Při připojení to je `400 cross_origin_redirect` s cílovou adresou, aby ji uživatel mohl potvrdit přes `allow_origins` a zkusit znovu. Za běhu je to `ReauthRequired` s důvodem `endpoint_moved`.
- `http` jen pro adresy, které se přeloží na loopback, a jen se zapnutou volbou `dav.allow_private` (testy s Radicale). Jinde se heslo nešifrovaně neposílá nikdy; samostatná volba `dav.allow_http` neexistuje.

**Opětovné připojení** po `ReauthRequired`: stejné volání s `account` id. Zjišťování musí najít stejné normalizované principaly jako uložený účet, a to každý, který účet má: CalDAV i CardDAV (kapitola 5.1). Liší-li se kterýkoli, nebo chybí-li, `400 subject_mismatch` a uložený účet se nezmění. Účet tak nejde potichu přesměrovat na jiný server nebo jiného uživatele.

**Ochrana odchozích adres** (vstup od uživatele je cesta k SSRF): adresa po překladu DNS nesmí být loopback, privátní, link-local, CGNAT, multicast ani nespecifikovaná (pokud to konfigurace `dav.allow_private` nepovolí). Kontroluje se přeložená IP a spojení jde na ni (žádný druhý překlad, ochrana proti DNS rebinding). Přesměrování nejvýš 5, každé přes stejnou kontrolu i přes povolené originy, nikdy z `https` na `http`. Vzor: `network-origin.ts` v Musubi. Tělo odpovědi má strop (32 MB) a XML parser nerozbaluje externí entity.

## 6. Google Tasks a People

### 6.1 Scope a zjišťování

- `SCOPES` v `oauth.rs` jsou `calendar.readonly`, `calendar.events`, `tasks` a `contacts` (vše pod `https://www.googleapis.com/auth/`), s `include_granted_scopes=true`. Scope pro zápis se žádají už ve fázi 2, aby zápisy fáze 3 nepotřebovaly druhý souhlas (otevřená otázka 2, rozhodnuto 24. 11. 2026). `calendar.readonly` zůstává kvůli čtení `calendarList`, které `calendar.events` nepokrývá.
- Google dovoluje uživateli jednotlivé scope na obrazovce souhlasu odškrtnout. Udělené scope se nikam neukládají (`AccountTokens` ani `AccountCx` je nenesou) a ukládat je není potřeba: zjišťování zavolá `tasklists.list` a `people.connections.list` s `pageSize=1` a chybějící scope znamená druh v `Discovery.unauthorized`. Chybějící scope pozná adaptér podle obou tvarů. T10 ukázala: Tasks vrací `403 PERMISSION_DENIED` s `errors[].reason = insufficientPermissions` **i** s `ErrorInfo.reason = ACCESS_TOKEN_SCOPE_INSUFFICIENT`, People jen s `ErrorInfo`. Vypnuté API v projektu je `ErrorInfo.reason = SERVICE_DISABLED` (Tasks navíc `errors[].reason = accessNotConfigured`); adaptér ho bere stejně jako chybějící scope (druh v `Discovery.unauthorized`, později `MissingScope`). Scope se kontroluje dřív než zapnutí API. Jiné `403` je `Permanent`. Stejná chyba později v `changes()` nebo `fetch()` je `SyncError::MissingScope` (kapitola 3.5). Engine výsledek uloží do `accounts.missing`.
- Kolekce neudělaného druhu se nemaže a nezakládá. Zkouška, která selže jinak než chybějícím scope, dá druh do `Discovery.incomplete` (kapitola 3.5). Pohled na účet hlásí `missing: ["task"]` a odkaz na opětovný souhlas (`POST /v1/accounts` s `account`). Odpovídá kapitole 3.3 návrhu: chybějící oprávnění je neúplné zjišťování, ne smazání.
- Účty připojené ve fázi 1 mají jen `calendar.readonly`. Tasks a People u nich začnou až po opětovném souhlasu.
- Zjišťování: `calendarList` (beze změny), `tasklists.list` (každý seznam je kolekce `Task`), pro People jedna pevná kolekce `people/me/connections` (`Contact`, jméno „Kontakty").

### 6.2 Tasks

- Čtení: `tasks.list` s `showCompleted=true`, `showHidden=true`, `showAssigned=true`, `maxResults=100`, stránkování `pageToken`. Bez `showAssigned` Google vynechá úkoly přiřazené z Dokumentů a prostorů Chatu; patří uživateli stejně. `assignmentInfo` zůstává v surové vrstvě, model ho nenese. Zápisy do přiřazených úkolů jsou omezené (nesmí být rodičem, úkol z Dokumentů nemá poznámky, smazání smaže i originál), což řeší až fáze 3.
- `Full`: bez `updatedMin`, `showDeleted=false`. Nepřítomnost po úplném čtení znamená smazání.
- Delta: `updatedMin = ts − 60 s`, `showDeleted=true`. `deleted: true` je odebrání. Nový `ts` je největší `updated` z odpovědí (hodiny serveru), bez výsledků se nemění. Překryv 60 s kryje shodné časy; znovu viděný úkol se stejným `etag` engine přeskočí podle validátoru.
- Vypršení kurzoru Tasks nemají. Neplatný `pageToken` (`400`) je `CursorExpired` jako u kalendáře.
- Push nemají. Kolekce patří adaptivnímu dotazování (kapitola 7).
- Levná kontrola není. `tasklists.updated` se podle T10 posune při vložení úkolu, ale přejmenování úkolu ho nezmění, takže změny neodhalí. Po smazání, dokončení a vyčištění se změnil, ale nejde říct, kterým krokem. Adaptér čte `tasks.list` s `updatedMin` u každého seznamu.
- Bez `showDeleted`/`showHidden` vynechá `tasks.list` smazané a skryté úkoly i s `updatedMin` (T10). Smazaný úkol má dál `status: needsAction`; odebrání pozná adaptér jen podle `deleted: true`. Klientské `id` u `tasks.insert` Google ignoruje.
- Skryté úkoly (`hidden: true`, dokončené a vyčištěné v aplikaci Google) se synchronizují jako živé položky s příznakem `CalendarTask.hidden = true`; klient je může schovat sám. Výchozí volba; otevřená otázka 6.

### 6.3 People

- Čtení: `people.connections.list` s pevným `personFields` (jména, e-maily, telefony, adresy, organizace, narozeniny, poznámky, URL, přezdívky, fotky, členství, metadata, `clientData`), `pageSize=1000`, `requestSyncToken=true`.
- Pevné `personFields` jsou součást kurzoru: jejich změna (nová verze mapování) vynutí úplné čtení, protože delta nevrátí nová pole u nezměněných kontaktů. Google token s jinými `personFields` podle T10 přijme a token jde použít opakovaně; kapitola 2.7 návrhu tvrdila opak.
- Delta: `syncToken`. `metadata.deleted: true` je odebrání.
- Token vyprší **7 dní po úplném čtení**, které ho vydalo (providers.md, O8, a dokumentace Googlu), ne 7 dní od posledního použití. Inkrementální čtení platnost neprodlužuje (K10, [live-k10.md](../research/phase2/live-k10.md) kap. 6): token A bez delt i token B s denními deltami (poslední 2 dny před pokusem) byly 8 dní po úplném čtení oba vypršelé. Proto:
  - Odpověď `400` nebo `410` na čtení s tokenem je `CursorExpired`. Neplatný token je podle T10 `400 INVALID_ARGUMENT` bez `ErrorInfo`, vypršený podle K10 `400 FAILED_PRECONDITION` s `ErrorInfo` `EXPIRED_SYNC_TOKEN`. Adaptér `EXPIRED_SYNC_TOKEN` nehledá, stačí mu stav.
  - Úplné čtení kontaktů tak proběhne zhruba jednou týdně na účet. Cena: `ceil(počet kontaktů / 1000)` požadavků; první stránka má zvláštní kvótu a může vrátit `429` (níže).
  - Úplné čtení maže nepřítomností, takže ho hlídá existující ochrana proti hromadnému mazání (ověření přes `fetch`). Týdenní opakování ji nesmí spouštět falešně: test v K6 s 5 000 kontakty a vypršeným tokenem nesmí nic smazat.
- Zvláštní kvóta na první stránku úplného čtení (`429`) je `RateLimited`; engine pozdrží celé úplné čtení, ne jen stránku.
- Validátor je `etag` osoby.
- Skupiny (`contactGroups`) a `otherContacts` ve fázi 2 nejsou (kapitola 11.3). Členství osoby zůstává v surové vrstvě.

### 6.4 Falešný server Google

`musubi-testkit::google` dostane endpointy `tasklists`, `tasks` a `people.connections` se stejnými chybami jako kalendář (`Fault`): `429` s `Retry-After`, `5xx`, neplatný `pageToken`, `EXPIRED_SYNC_TOKEN` (tvar ověří K10), neplatný sync token jako `400 INVALID_ARGUMENT`, `403` chybějícího scope a vypnutého API v tvaru každého API (Tasks `insufficientPermissions` s `ErrorInfo`, People jen `ErrorInfo`). Tvary odpovědí odpovídají zaznamenaným odpovědím z T10 v `crates/musubi-google/tests/fixtures/live/t10/`; testy falešného serveru je porovnávají.

## 7. Adaptivní dotazování

### 7.1 Na co se vztahuje

- Kolekce bez otevřeného kanálu pushe: DAV, Tasks, People a kalendáře Googlu, které push odmítly (svátky: `400 pushNotSupported`, live-google.md).
- Kalendář Googlu s otevřeným kanálem má dál pojistné dotazování `poll_every_push` (3600 s). Adaptivní politika se ho netýká.
- Kalendář, jehož kanál zanikl a obnova selhala, je do další úspěšné obnovy adaptivní.

### 7.2 Interval

Engine drží v paměti u kolekce počítadlo `quiet` (čtení za sebou bez změny). Interval je `clamp(min · 2^quiet, min, max)` podle úrovně zájmu tenanta:

| Úroveň | Kdy | `min` | `max` |
| --- | --- | --- | --- |
| aktivní | `POST /v1/interest` za posledních 120 s | 15 s | 60 s |
| běžná | jinak | 2 min | 15 min |
| spící | žádný zájem 7 dní (od restartu se počítá jako běžná) | 1 h | 6 h |

- Změna (stránka s `upserts` nebo `removals`, ne jen se shodnými `stubs`) vrátí `quiet` na 0.
- Chyby mají dál stávající odklad (`backoff`). Pro chybu se interval nezkracuje.
- K intervalu se přičte náhodný rozptyl ±10 %, aby se kolekce jednoho účtu nestahovaly naráz.
- Meze jsou v `Config` enginu a v sekci `sync` konfigurace `musubi-syncd` (`"sync": {"active": {"min": 15, "max": 60}}`, sekundy; chybějící pole nechá výchozí hodnotu).
- K9 výchozí čísla podle D2 **ponechala**. Kolekce beze změn stojí za hodinu při aktivní úrovni 60 požadavků (rozpočet 240), při běžné 5 (30) a při spící 1 (6). Každá kontrola je jeden levný požadavek (prázdný `sync-collection` nebo `PROPFIND` hloubky 0).
- Kratší `max` aktivní úrovně by zkrátil latenci (D4: p90 46 s) za dvojnásobek požadavků. Dokud není známá kvóta Tasks (otázka 7 v 11.4), K9 nezrychluje. Rezerva vůči rozpočtům dává K10 prostor zrychlit, pokud to kvóta dovolí.
- Kvóty hlídá stávající omezovač podle `limits.requests_per_minute`. Interval ho neobchází.
- Kolekce s validátorem `musubi:sha256:` (server bez ETagů, kapitola 3.3) stahuje při každém čtení všechna těla, proto při aktivním zájmu nemá meze aktivní úrovně, ale běžné. Spící tenant ji dotazuje se spící úrovní.

### 7.3 Zrychlení při zájmu

- `Engine::touch(tenant)` volá `musubi-syncd` **jen** při `POST /v1/interest` (bez těla, rozsah čtení). Klient ho volá, když uživatel data opravdu vidí (otevřený kalendář, popředí aplikace), nejvýš jednou za 60 s.
- Připojené SSE, `/v1/changes`, `/v1/entities` ani `/v1/items` zájem **nejsou**. Musubi drží SSE otevřené trvale a na pozadí po každé změně dočítá `/changes` a entity; kdyby se čtení počítalo, změna by vyvolala čtení, čtení zájem a zájem další dotazování. Každý tenant by byl pořád aktivní a každá kolekce by se četla každých 15 s (240 požadavků za hodinu, riziko kvóty Tasks a iCloudu).
- Přechod tenanta z běžné nebo spící úrovně do aktivní zařadí úlohy `Sync` všech jeho adaptivních kolekcí s `due ≈ now`, kromě kolekcí s validátorem `musubi:sha256:`. Fronta je už zdvojit neumí: `enqueue` při shodě dělá `due = min(due, ?)`, takže stačí zařadit.
- Přechod se počítá nejvýš jednou za 120 s na tenanta. Díky levné kontrole (ctag, kapitola 5.2) stojí zrychlení u nezměněné kolekce jeden požadavek.
- Úroveň zájmu je jen v paměti. Ztráta po restartu znamená nejvýš jeden interval běžné úrovně.

### 7.4 Souběžnost na účet

`limits.max_concurrency_per_account` (kapitola 3.5) omezí počet běžících úloh `Sync` a `Discover` jednoho účtu. Úloha nad limitem se nezačne a vrátí se do fronty s `due` + 1 s; skončí-li dřív jiná úloha účtu, spustí se hned ta, která čeká nejdéle. Dnes engine drží jen „jedna úloha na kolekci a jedno zjišťování na účet"; to platí dál.

## 8. Konformační sada

### 8.1 Tvar

- Scénáře jsou jazykově neutrální JSON v `crates/musubi-testkit/conformance/*.json` (kapitola 6.3 návrhu). Popisují logické objekty (událost s názvem a časem, úkol, kontakt, skupina), kroky u poskytovatele (vytvořit, změnit, smazat, vypršet kurzor, chyba) a očekávání nad API `musubi-syncd` (`/v1/entities`, `/v1/changes`, stav kolekce).
- Běžec `crates/musubi-testkit/tests/conformance.rs` spustí `musubi-syncd` jako proces (stejně jako dnešní e2e testy) proti cíli. Cíl implementuje `trait Target`: `connect`, `put`, `delete`, `expire_cursor`, `inject(Fault)`. Krok, který cíl neumí (Radicale neumí vstřikovat chyby), skončí jako „přeskočeno s důvodem" a běh vypíše seznam přeskočených scénářů. Tiché přeskočení není.
- Cíle: falešný Google (rozšířený v K6), falešný DAV v profilu `generic` a `icloud`, Radicale.

Scénáře (každý pro všechny druhy, které cíl podporuje):

| Scénář | Google | DAV fake | Radicale |
| --- | --- | --- | --- |
| úvodní čtení (u událostí okno, pak úplné) | ano | ano | ano |
| stránkování přes víc stránek | ano | ano | ano (adaptér dělí) |
| inkrement: vytvořit, změnit, smazat | ano | ano | ano |
| beze změny: žádný záznam v žurnálu, žádné `multiget` | ano | ano | ano |
| vypršený kurzor → úplné čtení, smazání až po něm | ano | ano | ano (token zneplatní běžec, kapitola 8.3) |
| `429`/`503` s `Retry-After` | ano | ano | přeskočeno |
| `401` → `ReauthRequired`, po opětovném připojení pokračuje | ano | ano | ano (změna hesla v htpasswd) |
| nová a odebraná kolekce při zjišťování | ano | ano | ano |
| neudělaný druh: kolekce se nemaže | ano | — | — |
| pád `kill -9` uprostřed stránky | ano | ano | — (stačí jeden cíl na protokol) |
| neznámá pole přežijí v surové vrstvě bajt po bajtu | ano | ano | ano |
| smíšený kalendář VEVENT + VTODO | — | ano | ano |
| skupina kontaktů (vCard 4 `KIND:group` i Apple) | — | ano | ano |

### 8.2 Falešný DAV server

`musubi-testkit::dav` (axum, stejně jako falešný Google): kalendáře a adresáře v paměti, `PROPFIND`, `REPORT` (`sync-collection`, `calendar-query`, `calendar-multiget`, `addressbook-multiget`), `GET`, well-known, principal a home sety. Vstřikování chyb přes `Fault`:

- `403` s `valid-sync-token`; `507` zkrácení;
- kolekce bez `getctag`, bez `sync-collection`, bez obojího;
- `503` a `429` s `Retry-After`; pomalá odpověď;
- přesměrování na partition host a mimo něj; `404` kolekce;
- `401`;
- slabý a chybějící ETag; ETag změněný mezi výpisem a `multiget`; objekt smazaný mezi nimi;
- režim `icloud` podle T11: partition hosty s `:443`, `current-user-privilege-set` z T11, `supported-address-data` `404`, vCard 3.0, kolekce v `sync-collection`, `412` u CardDAV, `400` u `addressbook-multiget` s kolekcí.

Počítadlo požadavků po metodách, aby testy ověřily levnou kontrolu (jeden `PROPFIND`) a že se stahuje jen změněné.

### 8.3 Radicale v CI

Doporučení: **Radicale 3.9.0** (z 25. 10. 2026; 3.9.1 je z dneška, tedy příliš čerstvá). Proč Radicale:

- umí všechno, co plán potřebuje (ověřeno ze zdrojů 3.9.0): `sync-collection` s `403` a `valid-sync-token` na neplatný token, `calendar-multiget`, `addressbook-multiget`, `getctag`, `supported-report-set`, `current-user-principal`, home sety, well-known, VTODO;
- je to jeden proces v Pythonu bez databáze a bez kontejneru: spustí se z testu na volném portu s dočasným adresářem a skončí s ním;
- konfigurace z příkazové řádky: `python3 -m radicale --server-hosts 127.0.0.1:PORT --auth-type htpasswd --auth-htpasswd-filename F --auth-htpasswd-encryption plain --storage-filesystem-folder D`;
- licence GPL-3.0 nevadí: je to externí testovací proces, ne závislost binárky ani `Cargo.lock`.

Hermetičnost:

- `crates/musubi-testkit/radicale/requirements.txt` s přesnou verzí a hashi (`pip install --require-hashes`), do venv v CI. Bez sítě za běhu testu.
- `musubi-testkit::radicale::Radicale::start()` najde venv podle `MUSUBI_RADICALE`. Bez proměnné test Radicale selže s návodem; v jobu `conformance` je proměnná vždy nastavená.
- Vypršení tokenu: Radicale tokeny sám nezneplatní. Běžec nemůže `musubi-syncd` podstrčit cizí token (kurzor je uvnitř úložiště), proto smaže uložené tokeny kolekce (`.Radicale.cache/sync-token`). Token, který server už nenajde, Radicale odmítne `403` s `valid-sync-token` stejně jako token nikdy nevydaný (K9, scénář `expired_cursor` prochází).
- Odezva Radicale mezi verzemi: hash v `requirements.txt` mění jen PR s důvodem.

Další DAV servery (Baïkal, Nextcloud, Stalwart) se ve fázi 2 nepouštějí. Kontejnery by zpomalily CI a falešný DAV pokryje odchylky.

### 8.4 Zlaté fixtures kodeků

- `musubi-ical`: VEVENT (běžné, opakované s výjimkami, celodenní, s vlastní VTIMEZONE, s Windows TZID), VTODO (s rodičem, opakovaný, dokončený), vCard 3.0 a 4.0, Apple skupina. Fixtures z korpusu spiku calcard a z T11 (anonymizované).
- `musubi-google`: Tasks a People z T10 (bez osobních dat).
- Property testy: dekódování nikdy nespadne (libovolné bajty i mutace fixtures); `Decoded::Canonical` je deterministické.

## 9. Kontrolní body

Pořadí je závazné jen tam, kde to říkají závislosti. K0 je brána. T10 a T11 spouští koordinátor, ne pracovník ani CI.

```
K0 ─┬─ K1 úložiště ─── K5 engine ───────────────────────────┐
    ├─ K2 musubi-ical ──────────────────────────────────────┤
    ├─ K3 falešný DAV + Radicale ─ K4 musubi-dav ─┬─────────┼─ K8 server ─ K9 důkaz ─ K10 živá kontrola ─ K11 zmrazení v0 ─ K12 výskyty úkolů ─ K13 úkoly iCloudu
    │                                             └─ K7 iCloud ───────────────── (→ K9)
    ├─ T10 živě Google Tasks/People ─ K6 Google Tasks/People┘
    └─ T11 živě iCloud ──────────────────────────────── (→ K7)
```

Závislosti, které diagram zjednodušuje: K5 závisí jen na K0 a K1, ne na K2 (testuje s `FakeProvider` a testovacím kodekem). K8 závisí na K1, K2, K3, K4, K5 a K6 výslovně; K3 kvůli harnessu Radicale v e2e testu. K9 čeká na K7 a K8.

### K0. Rozhraní v0 a kostra

- **Cíl:** zafixovat rozhraní mezi crates, aby K1–K6 běžely souběžně bez dohadování.
- **Crates:** `musubi-model` úplně podle kapitoly 3 (druhy a kanonické typy, `RemoteObject.kind`, `MediaType`, `ChangePage.stubs`, schopnosti po kolekcích, `Credential`, `Credentials`, `Endpoint`, `TokenRefresh`, `SyncError::Rediscover` a `MissingScope`, `Discovery.endpoint` a `unauthorized`, nové operace `TenantStore` a `ControlStore`, dokumentace `PushSource::subscribe`) a `#[non_exhaustive]` s konstruktory podle kapitoly 3.8. `musubi-ical` s `kind_of` hotovým a testovaným; zbytek kostra. `musubi-dav` kostra. Stávající crates se přizpůsobí tak, aby se přeložily a testy prošly (Google vyplní `RemoteObject.kind` a staví struktury přes konstruktory, engine `Credential::Bearer` a větve `_`).
- **Hranice s K1:** K0 přidá jen signatury. Nové operace `TenantStore` a `ControlStore` v `musubi-store-sqlite` mají tělo `todo!("K1")`; žádný stávající test je nevolá. `TokenVault` v K0 přejde na `Credentials`, ale umí jen `Credentials::OAuth` ve formátu fáze 1; `Basic` vrátí chybu a dodá ho K1.
- **Dále:** tabulka `ALLOWED` a `DEV_FORBIDDEN` (kapitola 2), `CONTRIBUTING.md`, nové závislosti v `deny.toml`, `FakeProvider` umí `stubs`, `kind` a popis s výběrem delty po kolekcích.
- **Přijetí:**
  - CI zelené, včetně `cargo deny check` s `calcard` a `quick-xml`;
  - `dependency_direction` zná oba crates a zastaví `musubi-engine` → `musubi-dav`;
  - starý `collections.meta` bez nových polí se přečte (test serde);
  - `FakeProvider` implementuje nový kontrakt bez `todo!()`.
- **Závisí na:** nic.
- **Souběžně:** nic; je to brána. T10 a T11 mohou běžet už teď.

### K1. Úložiště

- **Cíl:** kapitola 4 a pečetění `Credentials`.
- **Crates:** `musubi-store-sqlite`, `musubi-syncd` (jen `crypto.rs`).
- **Přijetí:**
  - `MAIN_V2` migruje soubor fáze 1 s daty; `list_entities` stránkuje úkoly a kontakty po `id` a nevrací náhrobky ani entity jiného druhu;
  - `stale_items` a `redecode`: přepočet bez změny kanonického tvaru nepřidá záznam do žurnálu, se změnou přidá;
  - `control.db` z fáze 1 (bez `schema`, se starou tabulkou `channels`) se otevře a dostane verzi 2; soubor s verzí 3 vrátí `SchemaTooNew` a zůstane bajtově stejný;
  - blob zapečetěný fází 1 se otevře jako `Credentials::OAuth`; `Basic` projde pečetěním a otevřením a neotevře se pod jiným účtem;
  - `push_resource` se zapíše a přežije výměnu kanálu;
  - `accounts.endpoint` a `accounts.missing` se zapíšou a přečtou;
  - **čtenář fáze 1:** test drží kopii DDL `CONTROL` a struktury `Plain` z commitu `b2e7758` (fáze 1). Nad `control.db` po migraci na verzi 2 přečte účet Google dotazy fáze 1 a blob rozpečetí kódem fáze 1. Hlídá, že migrace nemění stávající účty Google; návrat je i tak obnova zálohy (kapitola 4.4).
- **Závisí na:** K0.
- **Souběžně:** K2, K3, K4, K6.

### K2. `musubi-ical`

- **Cíl:** kodeky iCalendar a vCard a řetěz zón (kapitoly 3.1 a 3.7).
- **Crates:** `musubi-ical`.
- **Přijetí:**
  - zlaté fixtures z kapitoly 8.4 dávají očekávaný kanonický tvar (`insta`);
  - každý krok řetězu zón má fixture; vlastní VTIMEZONE se dvěma pravidly dává stejné výskyty jako ekvivalentní IANA zóna (přes `musubi-recurrence` v dev-testu) po dobu 20 let; nepřevoditelná VTIMEZONE dá `time_zone: "/<TZID>"` bez záznamu v `time_zones` (zóna nevyřešená), nikdy UTC ani plovoucí čas;
  - prostředek s více komponentami (kapitola 3.2): hlavní VEVENT s dvěma výjimkami dá jednu položku s `recurrence_overrides`; prostředek jen s výjimkami dá událost podle nejdřívější výjimky;
  - property test: libovolné bajty i mutace fixtures nespadnou;
  - test, že crate nevolá serializaci celého objektu (`to_string` na `ICalendar`/`VCard`): grep v testu nad zdroji;
  - propustnost dekódování změří benchmark D3 (jen měří).
- **Závisí na:** K0.
- **Souběžně:** K1, K3, K4, K6.

### K3. Falešný DAV, Radicale a běžec konformační sady

- **Cíl:** testovací infrastruktura z kapitoly 8 dřív, než ji K4 potřebuje.
- **Crates:** `musubi-testkit`, `.github/workflows/ci.yml`.
- **Přijetí:**
  - falešný DAV odpovídá na všechny metody z kapitoly 8.2 a každý `Fault` má test tvaru odpovědi (jako `google_server.rs`);
  - harness Radicale spustí server, založí kalendář, adresář a uživatele a po testu po sobě nic nenechá; job `conformance` v CI ho instaluje podle hashů;
  - formát scénářů a `trait Target` jsou hotové; běžec pustí jeden scénář (úvodní čtení) proti falešnému Googlu přes `musubi-syncd` fáze 1.
- **Závisí na:** K0.
- **Souběžně:** K1, K2, K4, K6.

### K4. `musubi-dav`: obecný profil

- **Cíl:** kapitoly 5.1–5.3 a 5.5 (bez API) pro profil `generic`.
- **Crates:** `musubi-dav`.
- **Přijetí (proti falešnému DAV a Radicale, bez enginu):**
  - zjišťování přes well-known i přímou adresu najde principal, home sety a kolekce se správným druhem, deltou a přístupem;
  - `Window`, `Full` a delta podle tabulky v kapitole 5.2 pro všechny tři úrovně delty; levná kontrola s nezměněným ctag pošle právě jeden požadavek;
  - každý řádek tabulky v kapitole 5.3 má test, včetně `507` uvnitř `207` multistatus a holého `403` bez `valid-sync-token` (bez sestupu delty);
  - sestup delty se zapíše do `Endpoint.state` a další zjišťování ho nezruší, i když server `sync-collection` dál inzeruje;
  - zjišťování s oddělenými `caldav_url` a `carddav_url` na různých hostech;
  - `multiget` po dávkách `max_batch`;
  - ochrana adres: odmítne loopback a privátní adresy (pokud konfigurace nedovolí `dav.allow_private`), `http` mimo loopback vždy, přesměrování na ně a přesměrování mimo povolené originy (cíl nedostane žádný požadavek, tedy ani hlavičku `Authorization`); test s DNS jménem, které ukazuje na `127.0.0.1`.
- **Závisí na:** K0; testy potřebují K3 (lze psát souběžně, přijetí až po K3).
- **Souběžně:** K1, K2, K5, K6.

### K5. Engine

- **Cíl:** kapitoly 3.4–3.7, 7 a přepočet z kapitoly 10.
- **Crates:** `musubi-engine` (`ingest.rs`: `event_zone`; `musubi-recurrence` beze změny).
- **Převzato z K0:** `Event::SCHEMA_VERSION` je do K5 stále 1. K5 ho zvýší na 2 v tomtéž PR jako dekodér, který plní `time_zones`, a přepočet uložených položek (kapitola 3.7). Stránku se `stubs` engine do K5 odmítá jako `Permanent` („pages with stubs are not supported yet"); K5 to nahradí stahováním podle kapitoly 3.4.
- **Přijetí (s `FakeProvider` a `musubi-store-sqlite` jako dev-závislostí):**
  - registr: dva `FakeProvider` s různým `ProviderId` a popisem procházejí stejnými testy; objekt druhu bez kodeku se uloží jen surově;
  - `stubs`: shodný validátor nestáhne nic, rozdílný stáhne přes `fetch` po dávkách; pád mezi výpisem a stažením stránku zopakuje bez duplicit; objekt chybějící ve `fetch` u delty nic nezmění, u úplného čtení zmizí nepřítomností;
  - `Pass::Full` od proudu s kurzorem delty smaže nepřítomné;
  - `Rediscover` zařadí `Discover` a odloží úlohu kolekce; `ReauthRequired` u účtu bez `oauth()` neobnovuje token;
  - `Discovery.unauthorized`: kolekce druhu zůstanou, účet hlásí chybějící druh; `MissingScope` z `changes()` označí kolekci `missing_scope`, nezkouší ji znovu a zařadí `Discover`; další zjišťování, které druh už hlásí jako povolený, `missing_scope` zruší, vyčistí `accounts.missing` a zařadí `Sync`, po kterém kolekce znovu synchronizuje;
  - zóny (kapitola 3.7): `event_zone` vyřeší `/TZID` z `time_zones` přes `jiff::tz::TimeZone::posix`; test indexu výskytů s vlastní zónou dává stejné výskyty jako ekvivalentní IANA zóna; `/TZID` bez záznamu nemá řádky výskytů a `range` ji vrátí v `unindexed`, a to zvlášť pro **jednorázovou** událost, opakovanou událost i výjimku s `master` (jednorázová se v `unindexed` neobjeví v okně o týden dál); `extend_index` nad ní nevytvoří řádky;
  - událost z prostředku s více komponentami (`recurrence_overrides` z výjimek) má v indexu přesunuté a zrušené výskyty správně;
  - adaptivní dotazování s pevnými hodinami: interval roste od `min` do `max`, změna ho vrátí na `min`, `touch` zařadí úlohy s `due ≈ now` a druhý `touch` do 120 s nic nepřidá; kolekce s otevřeným kanálem zůstává na `poll_every_push`;
  - `max_concurrency_per_account = 2` nepustí třetí úlohu účtu;
  - přepočet: změna `MAPPING_VERSION` v testovacím kodeku přepočítá uložené položky jednou (druhý start nic nedělá), bez síťového volání.
- **Závisí na:** K0, K1 (dev-závislost).
- **Souběžně:** K2, K3, K4, K6. Uvnitř jde rozdělit mezi dva pracovníky: příjem (`ingest.rs`, registr, `stubs`, přepočet) a plánování (`jobs.rs`, adaptivní dotazování, souběžnost, `Rediscover`).

### T10. Živá kontrola Google Tasks a People (spouští koordinátor)

- **Cíl:** potvrdit tvary a chování, na kterých stojí K6. Na stávajícím testovacím účtu Google. Zápisy (vložení a smazání úkolu, změna a smazání kontaktu) jdou **jen do testovacího účtu** a jen do seznamu a kontaktů, které T10 sama založí; Musubi sám nic nezapisuje.
- **Kroky:** T10 z [providers.md](../research/phase0/providers.md) (vložení s `id`, smazání, dokončení, vyčištění, pak `updatedMin` + `showDeleted` + `showHidden`); navíc: mění se `tasklists.updated` při změně úkolu; `people.connections.list` s `requestSyncToken`, změna kontaktu, delta, smazaný kontakt; odezva na token s jinými `personFields`; stav a tvar chyby u neplatného `syncToken`; chování při odškrtnutém scope (přesný tvar `403` u Tasks i People); dva nezávislé sync tokeny People z dvou úplných čtení s časem vydání (A se nechá ležet, B se denně posouvá deltami až do K10; kapitola 6.3); zpoždění mezi změnou kontaktu a jejím objevením v deltě (opakovaně, rozdělení).
- **Výstup:** `docs/research/phase2/live-google-tasks-people.md` a zaznamenané odpovědi jako fixtures (bez osobních dat).
- **Závisí na:** nic (stačí účet a skript); musí skončit před přijetím K6.

### K6. Google Tasks a People

- **Cíl:** kapitola 6.
- **Crates:** `musubi-google`, `musubi-testkit` (falešný server).
- **Přijetí:**
  - zjišťování vrátí kalendáře, seznamy úkolů a kolekci kontaktů; chybějící scope je v `Discovery.unauthorized`;
  - Tasks: úplné čtení, delta s překryvem bez zdvojení, smazání přes `deleted`, neplatný `pageToken` → `CursorExpired`;
  - People: úplné čtení se sync tokenem, delta, smazání, `EXPIRED_SYNC_TOKEN` → `CursorExpired`, `429` na první stránce → `RateLimited`; vypršený token u 5 000 kontaktů vede na úplné čtení, které nic nesmaže (kapitola 6.3);
  - `403` s `insufficientPermissions` i s `ACCESS_TOKEN_SCOPE_INSUFFICIENT` při zjišťování → `Discovery.unauthorized`, v `changes()` → `MissingScope`; jiné `403` → `Permanent`;
  - zlaté fixtures `TasksCodec` a `PeopleCodec` z T10.
- **Závisí na:** K0, T10.
- **Souběžně:** K1–K5, K7.

### T11. Živá kontrola iCloudu (spouští koordinátor)

- **Cíl:** potvrdit předpoklady profilu `icloud` (I1–I6). Na testovacím účtu iCloud, který dodá uživatel.
- **Kroky:** T11 z providers.md (`supported-report-set` u kalendáře a adresáře; `sync-collection` s prázdným tokenem a po jedné změně s vráceným; token starý 30 dní, pokud ho uživatel z dřívějška má, jinak vymyšlený; `PUT` s `If-Match` na kontakt jen pro záznam, **jen na testovacím účtu** a na kontaktu, který T11 sama založí); navíc: partition hosty z principalu (a zda home sety nesou výslovné `:443`), `current-user-privilege-set`, verze vCard, velikost dávky `multiget`, zda `sync-collection` zkracuje (`507`), chování při `503`.
- **Výstup:** `docs/research/phase2/live-icloud.md`, anonymizované odpovědi jako fixtures pro falešný DAV v režimu `icloud`.
- **Závisí na:** účet od uživatele; musí skončit před přijetím K7.

### K7. Profil iCloud

- **Cíl:** kapitola 5.4 podle výsledků T11.
- **Crates:** `musubi-dav`, `musubi-testkit` (režim `icloud` falešného DAV).
- **Přijetí:**
  - zjišťování přes partition host, včetně home setů s výslovným `:443`; adresa mimo povolené hosty nebo jiný origin objektu se odmítne;
  - vCard 3.0 a Apple skupiny projdou (kolekce jen s VTODO čte profil `icloud` od K13a);
  - souběžnost 2 a dávka `multiget` podle T11;
  - `401` vede na `ReauthRequired` s textem o hesle pro aplikace;
  - kalendář a adresář na různých partition hostech projdou zjišťováním i čtením.
- **Závisí na:** K4, T11.
- **Souběžně:** K5, K6.

### K8. Server

- **Cíl:** spojit vše v `musubi-syncd`.
- **Crates:** `musubi-syncd`.
- **Hotovo:**
  - registr s instancemi `google`, `dav`, `icloud` a jejich kodeky;
  - `POST /v1/accounts/dav` (kapitola 5.5) s ochranou adres podle konfigurace, povolenými originy a kontrolou subjektu při opětovném připojení;
  - nové scope Googlu a pohled na účet s `missing`;
  - `GET /v1/entities?kind=task|contact|contact_group&collection=…&after=…` přes `list_entities`; bez `kind` beze změny (rozsah událostí);
  - `Engine::touch` jen z `POST /v1/interest` (kapitola 7.3), ne z SSE ani čtecích endpointů;
  - pohled na účet DAV bez hesla.
- **Přijetí:**
  - e2e: připojení DAV účtu proti Radicale, první data v API, změna u Radicale v proudu změn do dvou intervalů aktivní úrovně;
  - špatné heslo vrátí `400 unauthorized` a nic neuloží; adresa `127.0.0.1` bez `dav.allow_private` vrátí `blocked_address`;
  - heslo se neobjeví v žádné odpovědi API ani v logu (test čte log na úrovni `trace`);
  - přesměrování na jiný origin při připojení vrátí `cross_origin_redirect` a cíl nedostane žádný požadavek (testovací server počítá požadavky); totéž při synchronizaci vede na `ReauthRequired` `endpoint_moved`;
  - opětovné připojení stávajícího účtu na jiný server nebo principal vrátí `400 subject_mismatch` a nic nezmění, i když se liší jen principal CardDAV a CalDAV sedí;
  - `https://host:443/…` a `https://host/…` jsou týž origin i týž principal;
  - `http://` na veřejnou adresu vrátí `blocked_address` i se zapnutým `dav.allow_private`;
  - připojené SSE ani čtení `/v1/changes`, `/v1/entities` a `/v1/items` nezvednou úroveň zájmu; `POST /v1/interest` ano;
  - účet Google fáze 1 bez nových scope dál synchronizuje kalendáře a hlásí `missing`.
- **Závisí na:** K1, K2, K3, K4, K5, K6.
- **Souběžně:** K7 (registr `icloud` je jeden řádek; K7 dodá profil).

### K9. Důkaz

- **Cíl:** kritéria z kapitoly 1.
- **Hotovo:**
  - všechny scénáře z kapitoly 8.1 proti všem cílům, job `conformance` v CI;
  - crash test `kill -9` během čtení DAV (proti falešnému DAV);
  - benchmarky D1–D4 (kapitola 11.2);
  - meze adaptivního dotazování doladěné podle D2.
- **Přijetí:** CI zelené na všech jobech; seznam přeskočených scénářů odpovídá tabulce v kapitole 8.1.
- **Závisí na:** K7, K8.
- **Souběžně:** nic.

### K10. Živá kontrola fáze 2 (spouští koordinátor)

- **Cíl:** celý `musubi-syncd` proti testovacímu účtu Google (Tasks a People) a iCloudu: první data, změna u poskytovatele v proudu změn, skutečná doba při aktivní a běžné úrovni.
- **Očekávání:** změna úkolu a události DAV do intervalu úrovně plus jedné delty; změna kontaktu People navíc se zpožděním propsání: T10 naměřila 0,1–0,2 s (čtyři vzorky z jednoho dne, účet s jedním kontaktem, tedy ne rozdělení), K10 ho změří znovu přes `musubi-syncd`. Delší zpoždění se nepočítá jako chyba.
- **Sync token People:** nejdřív 8 dní po T10 zkusí deltu s tokenem A (bez mezitímních delt) a s posledním tokenem řetězu B (s průběžnými deltami). Výsledek rozhodne, zda týdenní úplné čtení z kapitoly 6.3 nastává, a zapíše se k `(neověřeno)` v 6.3. Výsledek: oba vypršelé, týdenní úplné čtení nastává.
- **Výstup:** doplnění `docs/research/phase2/` o čísla a odchylky; opravy jako nové úkoly. Odchylka, která mění kontrakt, se opraví před K11.
- **Zápisy:** jen v testovacích účtech, stejně jako T10 a T11.
- **Závisí na:** K9.

### K11. Zmrazení v0

- **Cíl:** kapitola 3.8.
- **Hotovo:** `docs/contract/v0.md` a test `crates/musubi-testkit/tests/contract_freeze.rs` (hash modulů kontraktu včetně `error`, `id` a `time`).
- **Přijetí:** K9 a K10 prošly a jejich nálezy měnící kontrakt jsou opravené; CI zelené s `contract_freeze`. Bez účtu iCloud (otevřená otázka 1) `v0.md` výslovně uvede, že profil `icloud` je ověřený jen proti falešnému DAV.
- **Závisí na:** K10.

## 10. Nedodělky z fáze 1 jako položky plánu

1. **Jednorázový přepočet po změně `MAPPING_VERSION`.** Dnes se uložené položky přepočtou jen tehdy, když je Google pošle znovu (live-google.md). Úložiště: `stale_items` a `redecode` (K1). Engine: úloha `Redecode` na pozadí při startu, řízená meta řádky `mapping:<provider>:<kind>:schema` a `…:mapping` (`TenantStore::redecoded` a `set_redecoded`, K5); zapíšou se až po poslední úspěšné stránce. Bez síťového volání, ze surové vrstvy. Úprava, která ještě čeká na doručení (`pending`, `sent`, `uncertain` nebo `failed` čekající na přihlášení), se znovu použije nad nový tvar; přepočet ji nikdy neoznačí za doručenou (`reapply.rs`). Pokryje i zvýšení `Event::SCHEMA_VERSION` na 2.
2. **Dokumentace `PushSource::subscribe`.** Které chyby znamenají „kanál nevznikl" (kapitola 3.10). K0.
3. **`resourceId` kalendáře u kolekce.** `collections.push_resource` (K1); odebrání účtu ho použije k zastavení čekajícího kanálu i bez otevřeného sourozence (K5). Test: pád mezi `put_channel` (čekající) a `subscribe`, pak odebrání účtu bez otevřeného kanálu; falešný Google zaznamená `stop` s uloženým `resourceId`.
4. **Strážce `SchemaTooNew` pro `control.db`.** Verze v `meta` a číslované migrace (kapitola 4.3). K1.
5. **Přeskočení dopředu u drahých sérií** (otevřená položka 4 fáze 1: série s `TooExpensive` se dnes neindexuje vůbec). Ve fázi 2 se **neřeší** a zůstává otevřená; fáze 2 jen přidává do stejné cesty `unindexed` nevyřešené zóny (kapitola 3.7). Kapitola 11.3.

## 11. CI, benchmarky, mimo rozsah, otevřené otázky

### 11.1 CI

| Job | Změna |
| --- | --- |
| fmt, clippy, deny | beze změny; `deny` pokryje nové závislosti |
| test | nové testy crates; `dependency_direction` s novými crates; `contract_freeze` od K11 |
| conformance (nový) | `actions/setup-python` připnuté na SHA, Python 3.12, venv z `crates/musubi-testkit/radicale/requirements.txt` s `--require-hashes`, pak `cargo test -p musubi-testkit --test conformance --locked` s `MUSUBI_RADICALE`; na PR a `main` |
| bench-smoke | přidá D1–D4 v malém měřítku |
| nightly | přidá plné D1–D4, delší crash test DAV (1 000 kol) a fuzz kodeků `musubi-ical` (600 s) |

### 11.2 Benchmarky DAV

| Benchmark | Co měří | Cíl |
| --- | --- | --- |
| D1 | první data po připojení DAV účtu (falešný DAV s odezvou 50 ms na požadavek, 2 000 událostí) | okno kolem dneška do 2 s; měří se, nehlídá **(neověřeno, kolik dá iCloud)**. K9: okno (160 z 2 000 událostí) za 0,88 s, celé čtení za 3,0 s |
| D2 | cena nečinnosti: požadavky za hodinu na kolekci beze změn při každé úrovni zájmu | aktivní ≤ 240, běžná ≤ 30, spící ≤ 6; levná kontrola = 1 požadavek. Hlídá se v `bench-smoke` i `nightly`. K9: aktivní 60, běžná 5, spící 1, vždy 1 požadavek na kontrolu (kolekce se sync tokenem i jen s ctag); kolekce bez ETagů a ctag při aktivním zájmu 10 (jen se zaznamená) |
| D3 | propustnost dekódování `musubi-ical` (MB/s, VEVENT, VTODO, vCard) | měří se; fáze 0 změřila parse calcard 110–210 MB/s. K9: VEVENT 70,7 MB/s, VTODO 82,6 MB/s, vCard 86,9 MB/s (celé dekódování do modelu, ne jen parse) |
| D4 | latence změny u DAV do SSE | nejvýš interval úrovně + jedna delta; zveřejní se rozdělení, ne slib. People navíc nese zpoždění propsání u Googlu (T10: 0,1–0,2 s, čtyři vzorky z jednoho dne na účtu s jedním kontaktem), které falešný server nemodeluje; D4 ho uvede z T10 a K10. K9: aktivní úroveň (15–60 s), 15 změn v náhodných chvílích, p50 22 s, p90 46 s, max 47 s |

Měření K9: D1, D2 a D4 měří binárka `crates/musubi-testkit/src/bin/bench.rs` (`musubi-syncd` jako proces nad falešným DAV), D3 je `cargo bench -p musubi-ical`. D2 zrychlí čas 20× (v `bench-smoke` 60×): všechny meze vydělí stejným číslem a hodinu zkrátí na 180 s. Spící úroveň nastane až po 7 dnech bez zájmu, proto D2 dá spící meze na místo běžných. Čísla jsou z jednoho běhu na Intel Core Ultra 7 265K.

**B3t (K12d), rozsah nad událostmi a úkoly.** Měří binárka `bench.rs` (`b3t`) nad falešným DAV: 4 950 událostí a 50 týdenních sérií jako B3 (kapitola 6.5 plánu fáze 1), k tomu 5 000 úkolů (250 denních a 250 týdenních otevřených sérií, 1 000 bez data, 1 000 dokončených, zbytek jednorázové). Každý dotaz čte všechny stránky po 1 000 výskytech s kanonickým JSON, p99 z 500 dotazů v náhodných oknech za ±2,5 roku. Hodnoty „s úkoly“ jsou ze dvou běhů release na Intel Core Ultra 7 265K nad stejnými okny pro všechny dotazy; sloupec „bez úkolů“ je z dřívějšího běhu. B3 ve stejných bězích dává 7 dní 1,3–1,5 ms a 30 dní 3,7–4,3 ms, sloupec „bez úkolů" je B3t s 0 úkoly (počet `tasks` v `b3t` nastavený na 0; přepínač pro to binárka nemá). Všechny dotazy jedné délky okna běží nad stejnými okny (generátor se pro každý dotaz založí znovu), takže se jejich ceny dají porovnat.

| Dotaz | Výskytů | p99 bez úkolů | p99 s úkoly | Cíl |
| --- | --- | --- | --- | --- |
| 7 dní `kind=event` | ~45 | 1,1 ms | 0,9 / 1,0 ms | ≤ 10 ms, bez zhoršení proti B3 |
| 7 dní `kind=event,task` | ~1 090 | 0,9 ms | 18,8 / 17,8 ms | měří se |
| 7 dní `kind=event,task`, jen id | ~1 090 | 0,4 ms | 9,5 / 8,7 ms | měří se |
| 7 dní `kind=task&done=false` | ~1 040 | 0,2 ms | 16,9 / 17,0 ms | měří se |
| 30 dní `kind=event` | ~197 | 2,8 ms | 2,8 / 2,9 ms | ≤ 10 ms, bez zhoršení proti B3 |
| 30 dní `kind=event,task` | ~4 780 | 2,6 ms | 73,6 / 69,7 ms | měří se |
| 30 dní `kind=event,task`, jen id | ~4 780 | 1,2 ms | 34,7 / 32,8 ms | měří se |
| 30 dní `kind=task&done=false` | ~4 570 | 0,1 ms | 68,0 / 66,1 ms | měří se |
| velikost `main.db` | | 11,0 MB | 137,0 MB (WAL 4,2 MB) | měří se |

`kind=event` stojí stejně s úkoly i bez nich, protože jde přes index `occurrences_kind_time` (12.4, R1). Dotazy přes úkoly vracejí tisíce výskytů: polovinu času tvoří kanonický JSON (verze jen s id je zhruba dvakrát rychlejší) a zbytek je asi 8 µs na výskyt v pěti stránkách HTTP. Malé měřítko (495 + 5 událostí, 500 úkolů) běží v `bench-smoke` (`bench --smoke`) s mezí pro `kind=event` podle faktorů v kapitole 6.5 plánu fáze 1.

Latence u DAV, Tasks a People je omezená dotazováním. Cíl „do 500 ms od oznámení" pro ně neplatí, protože oznámení neexistuje. D4 to ukáže čísly (riziko 11 v kapitole 11.3 návrhu).

### 11.3 Mimo rozsah fáze 2

- Jakýkoli zápis k poskytovateli a vrstva záplat (fáze 3).
- WebDAV-Push (W1, po 1.0).
- Plánování a T12 (fáze 6).
- Přeskočení dopředu u drahých sérií (kapitola 10, bod 5).
- Google `contactGroups` a `otherContacts`; členství osob ve skupinách v kanonickém tvaru.
- Fotky kontaktů mimo databázi; indexy kontaktů podle e-mailu, telefonu a jména.
- Digest a OAuth pro DAV; DNS SRV.
- Microsoft Graph (fáze 7).
- Další DAV servery v CI (Baïkal, Nextcloud, Stalwart).

### 11.4 Otevřené otázky

Všechny otázky jsou vyřešené; otázka 4 čeká už jen na data pro `507` a dávku `multiget`.

1. **Testovací účet iCloud pro T11 a K10.** Dodá uživatel: Apple ID s 2FA a heslem pro aplikace, s kalendářem, adresářem a pár kontakty a skupinou. Bez něj K7 stojí jen na sekundárních zdrojích a K11 zmrazí v0 s výhradou, že profil `icloud` je ověřený jen proti falešnému DAV (kapitola 3.8). Zmrazení se kvůli účtu nezastaví, protože profil je data v `musubi-dav` a jeho oprava kontrakt nemění. **Vyřešeno:** uživatel dal pro T11 a K10 své Apple ID. K10 ověřila profil `icloud` živě a `docs/contract/v0.md` výhradu nenese.
2. **Scope pro zápis už teď?** Fáze 3 bude potřebovat `tasks` a `contacts` (bez `.readonly`) a `calendar.events`. Žádat je teď ušetří druhý souhlas, ale fáze 2 by držela víc oprávnění, než potřebuje (kapitola 7 návrhu: minimální scope). **Rozhodnuto 24. 11. 2026:** scope pro zápis už teď (kapitola 6.1). Účty připojené dřív je dostanou opětovným souhlasem.
3. **Stav a tvar chyby vypršeného sync tokenu** u People. Neplatný token je podle T10 `400 INVALID_ARGUMENT` bez `ErrorInfo` a adaptér ho bere jako `CursorExpired`. Vypršený je podle K10 `400 FAILED_PRECONDITION` s `EXPIRED_SYNC_TOKEN`, tedy také `CursorExpired`. Ověřeno.
4. **iCloud: zkracování `507`, velikost dávky `multiget`** **(neověřeno)**. `sync-collection` u CardDAV a `:443` potvrdila T11. Deltu po změně (CalDAV i CardDAV) a `PUT` s `If-None-Match: *` na nový prostředek potvrdila K10 ([live-k10.md](../research/phase2/live-k10.md)). `PUT` s `If-Match` potvrdila K13b na kalendáři úkolů ([live-k13.md](../research/phase2/live-k13.md) kap. 4.2): aktuální etag `204`, zastaralý `412`. Hvězdičky má iCloud prohozené: `If-None-Match: *` existující prostředek přepíše (`204`), `If-Match: *` na existující vrátí `412` a na neexistující vytvoří. Pro fázi 3: na ochranu hvězdičkou se na iCloudu nespoléhat.
5. **Rozsah úkolů podle termínu.** **Rozhodnuto 24. 11. 2026:** úkoly mají index výskytů a rozsah jako události, včetně rozbalení opakovaných úkolů, počítáno na nejhorší případ (kapitola 12, K12).
6. **Skryté úkoly Googlu** (`hidden: true`, vyčištěné dokončené). **Doporučená výchozí volba:** synchronizovat je jako živé položky s příznakem `CalendarTask.hidden` a nechat skrývání na klientovi (kapitoly 3.1 a 6.2). Pokud T10 ukáže, že je Google po čase maže, příznak to nemění. **Rozhodnuto 24. 11. 2026:** tak, jak je; klient je použije třeba pro skutečný počet dokončených úkolů.
7. **Meze adaptivního dotazování.** Výchozí čísla v kapitole 7.2 jsou odhad; kvóta Tasks API (podle K10 50 000 dotazů za den na projekt, [live-k10.md](../research/phase2/live-k10.md) kap. 5) může u většího nasazení vynutit delší `min` aktivní úrovně. K9 podle D2 výchozí meze ponechala: stojí čtvrtinu až šestinu rozpočtu (kapitola 7.2). Pro jednoho uživatele i malé nasazení kvóta stačí.

## 12. Index výskytů úkolů (K12)

### 12.1 Rozhodnutí a rozsah

**Rozhodnuto 24. 11. 2026** (otevřená otázka 5, kapitola 4.2): úkoly (`EntityKind::Task`, `CalendarTask`) dostanou stejný index výskytů a stejný dotaz na rozsah jako události. Opakovaný VTODO (`RRULE`, `RDATE`, `EXDATE`, výjimky s `RECURRENCE-ID`) se rozbalí stejnou cestou jako opakovaná událost. Google Tasks opakování přes API nedává, takže z Googlu jsou úkoly vždy jednorázové. Klient čte události i úkoly jedním dotazem, `GET /v1/entities?from&to`. Musubi se podle nového API přepíše, takže formát odpovědi nemusí zůstat zpětně kompatibilní (rozhodnuto 24. 11. 2026).

- **Kontrakt adaptéru v0 se nemění.** Moduly `kind`, `task`, `event` ani `time` se nemění a `contract_freeze` zůstane zelený. Mění se jen `store` (není v kontraktu, `docs/contract/v0.md`, ř. 18), `musubi-store-sqlite`, `musubi-engine` a `musubi-syncd`.
- **Kodeky se nemění.** `musubi-ical` už dnes skládá výjimky VTODO do `recurrence_overrides` s klíčem podle `start ?? due` (`ical.rs:838`). Zrušená výjimka je `{"excluded": true}` (`ical.rs:147`). Google dává `due` jen jako datum s `showWithoutTime` (`tasks.rs:396–399`).
- **Úkoly iCloudu jsou kolekce jen s VTODO na CalDAV** (K13, kapitola 5.4): profil `icloud` je čte stejně jako obecný. Opakované úkoly tak přicházejí z obecného CalDAV (Radicale a další) i z kalendářů úkolů iCloudu. Připomínky Apple od iOS 13 na CalDAV nejsou.
- `musubi-recurrence` se nemění. `Series` potřebuje jen kotvu (`DateTime`), zónu, délku, pravidla a výjimky. Úkol je dodá stejně jako událost.

### 12.2 Co je výskyt úkolu

**Kotva** `K = start ?? due`, tedy `DTSTART`, a bez něj `DUE`. Stejnou kotvu používá kodek pro klíče výjimek (`ical.rs:838`), takže `recurrence_id` z rozbalení a klíče v `recurrence_overrides` sedí. RFC 5545 (3.8.5.3) pro `RRULE` vyžaduje `DTSTART`. VTODO s `RRULE` jen s `DUE` je mimo normu, ale klienti ho posílají; index ho rozbalí od `DUE`, ne zahodí.

**Zóna** je `time_zone` úkolu (zóna `DTSTART`, jinak `DUE`, viz `ical.rs:775–780`). Vyhodnocuje se stejně jako u události: IANA název, `/<TZID>` z `time_zones`, `None` znamená plovoucí čas. Nevyřešená zóna nemá řádky a úkol se objeví v `unindexed` (kapitola 3.7), nikdy jako plovoucí.

**Rozpětí** jednoho výskytu (`d` = 1 den, pokud je `show_without_time`, jinak 0):

| Data úkolu | Začátek | Konec | Kotva |
| --- | --- | --- | --- |
| `DTSTART` + `DUE` | `start` | `due + d` | `start` |
| `DTSTART` + `DURATION` (`estimated_duration`) | `start` | `start + estimated_duration` | `start` |
| jen `DTSTART` | `start` | `start + d` | `start` |
| jen `DUE` (vždy u Google) | `due` | `due + d` | `due` |
| bez data | žádný řádek, žádná série | | |

- `DTSTART + DURATION` má význam podle RFC 5545 3.6.2, tedy `DUE = DTSTART + DURATION`. Kodek tu hodnotu ukládá do `estimated_duration` (`ical.rs:800–809`). Pro index platí význam z RFC jen tam, kde `DUE` chybí. `DUE` spolu s `DURATION` RFC zakazuje, takže jiný případ nevznikne.
- Datum bez času znamená celý den splatnosti, tedy `[due, due + P1D)` jako celodenní událost (podotázka 2 v 12.9). Google úkol s termínem 20. 11. je v okně 20. 11. v zóně dotazu (`floating = true`, rozšíření o ±14 h a přesný filtr přes `RangeQuery.zone` jako dnes).
- Čas `DUE` bez `DTSTART` dá výskyt nulové délky `[due, due]`. `TimeWindow::overlaps` ho počítá do okna, když `start <= t < end` (`time.rs:36`), a SQL `o.end >= ?1 AND o.start < ?2` také.
- Když `due < start` (vadná data), konec je `start` a do logu jde varování. Kontrakt řádku `end >= start` (`store.rs:452`) platí dál.
- **Opakování:** délka série je rozpětí předlohy jako nominální `Span` (`start.until(due) + d`). Výjimka v `recurrence_overrides` mění začátek přes člen kotvy (`start`, případně `due`) a délku přes druhý člen. `{"excluded": true}` je EXDATE, prázdný patch je RDATE, stejně jako u událostí (`ingest.rs:367–381`). `EXRULE` model úkolu nemá; `exrules` jsou prázdné.
- **Úkoly bez data** nejsou ve výsledku rozsahu ani v `unindexed`. Klient je čte výpisem `GET /v1/entities?kind=task`. Ten zůstává beze změny a vrací všechny úkoly, i ty s datem.

### 12.3 Stav úkolu v indexu

| Stav | Index | Rozsah |
| --- | --- | --- |
| `cancelled` předlohy nebo jednorázového úkolu | žádné řádky, stejně jako zrušená událost (`ingest.rs:242`) | nevrací; výpis ano |
| zrušená výjimka (`STATUS:CANCELLED` s `RECURRENCE-ID`) | kodek z ní udělá `excluded`, výskyt nevznikne | nevrací |
| `completed`, `failed` | řádky s `done = 1` | vrací s `"done": true` |
| `needs-action`, `in-process` | řádky s `done = 0` | vrací s `"done": false` |
| Google `hidden` (vždy dokončený) | `done = 1`; `hidden` je jen v kanonickém tvaru | vrací; klient rozhodne podle `canonical.hidden` |

- **Hotovo po výskytech:** `progress` z patche výjimky má přednost před `progress` předlohy. `COMPLETED` na předloze s `RRULE` tak označí všechny výskyty kromě těch, jejichž výjimka říká jinak. RFC 5545 to nedefinuje; plán se drží sémantiky patchů JSCalendar. RDATE (prázdný patch) bere stav předlohy.
- Stav se ukládá jako sloupec, ne jako filtr nad JSON. Server pak umí `done=false` (zobrazit jen otevřené úkoly jako blokující čas) a stránkování zůstane přesné. Klient také nemusí sám aplikovat patche, aby poznal stav výskytu.
- U událostí je `done` vždy 0.

### 12.4 Úložiště: `MAIN_V3`

Jedna nová migrace v `MAIN_MIGRATIONS` (`schema.rs:13`), líná při otevření jako `MAIN_V2`:

```sql
ALTER TABLE occurrences ADD COLUMN done INTEGER NOT NULL DEFAULT 0;
ALTER TABLE occurrences ADD COLUMN kind TEXT NOT NULL DEFAULT 'event';
CREATE INDEX occurrences_kind_time ON occurrences(kind, start, entity, rid);
CREATE INDEX occurrences_kind_long ON occurrences(kind, end) WHERE end - start > 604800000000;
-- Vynutí jednorázový přepočet úkolů (kapitola 10, bod 1), který jim spočítá výskyty.
UPDATE items SET schema_version = 0 WHERE kind = 'task' AND tombstone = 0;
DELETE FROM meta WHERE k GLOB 'mapping:*:task:schema' OR k GLOB 'mapping:*:task:mapping';
```

- **Proč ne `Task::SCHEMA_VERSION = 2`:** kanonický JSON úkolu se nemění. `SCHEMA_VERSION` je v hashovaném modulu `kind` a zvýšení by bylo změnou kontraktu bez důvodu. Index je odvozená data. Přepočet spustí migrace tak, že úkoly označí jako zastaralé (`stale_items` v `tenant.rs` hledá `schema_version <> ?`) a smaže meta řádky, které `redecoded` čte (`redecode.rs:55–60`). Při startu pak engine přes `redecode_write` → `item_write` přepočítá všechny úkoly ze surové vrstvy a funkce `redecode` v `tenant.rs` zapíše jejich řádky.
- **Sloupec `kind` v `occurrences`:** druh položky výskytu, hodnoty jen z `EntityKind::as_str`. Řádky před `MAIN_V3` jsou všechny události (úkoly řádky neměly), proto výchozí `'event'`. `insert_occurrences` bere druh z `items.kind` položky, takže ho zapisují `apply_page`, `redecode` i `extend_occurrences` bez změny `OccurrenceRow`. Indexy `occurrences_kind_time` a `occurrences_kind_long` jsou dvojčata `occurrences_time` a `occurrences_long` s druhem na začátku. Dotaz na jeden druh jde přes ně a řádků jiného druhu se nedotkne (riziko R1, K12d). Původní indexy zůstávají pro dotaz přes všechny druhy. Po vydání se `MAIN_V3` nemění.
- `ADD COLUMN` s konstantní výchozí hodnotou je v SQLite O(1). `UPDATE` sáhne jen na řádky úkolů, a to v transakci migrace.

**Změny `musubi-model::store`** (mimo kontrakt):

| Typ | Změna |
| --- | --- |
| `OccurrenceRow` | `done: bool` |
| `OccurrenceView` | `kind: EntityKind`, `done: bool` |
| `RangeQuery` | `kinds: Vec<EntityKind>` (neprázdné; jen druhy s výskyty), `done: Option<bool>` (`None` = vše) |
| `list_entities` | dokumentace už neříká „druhy bez výskytů"; chování beze změny |

**`range`** (`tenant.rs`) při dotazu na všechny druhy s výskyty (událost i úkol) druh nefiltruje a obě poloviny `UNION ALL` jdou přes `occurrences_time` a `occurrences_long` v pořadí stránek. Při jednom druhu dají obě poloviny `AND o.kind IN (…)` a jdou přes `occurrences_kind_time` a `occurrences_kind_long` (`INDEXED BY`). Při `done` přibude `AND o.done = 0` nebo `1`. Část `unindexed` filtruje druh v `EXISTS (SELECT 1 FROM items i …)`. Klíč stránkování `(start, entity, rid)` se nemění; `kinds` a `done` musí být na všech stránkách stejné, stejně jako dnes `collections`. `series_to_extend` a `extend_occurrences` se nemění: série úkolů jsou řádky `entities` se stejnými sloupci `series_first`, `series_last` a `indexed_until`.

**Přechod a návrat** (pravidla 4.4 platí beze změny):
- Před přechodem záloha binárkou K11.
- Binárka K11 tenanta s `MAIN_V3` odmítne (`SchemaTooNew`, `schema.rs:131`), takže návrat je obnova celé zálohy.
- Přerušený přepočet je bezpečný: úkoly mají dál `schema_version = 0` a meta řádky chybí, takže další start ho pustí znovu. Sync nezměněného úkolu mezitím úkol přepočítá také (`current()` je `false`, `ingest.rs:58`).
- Data se neztrácí. Migrace mění jen verzi u položek a odvozená meta.

### 12.5 Engine

- **`ingest.rs`:** větev `EntityKind::Task` v `item_write` (`ingest.rs:133`) zavolá novou funkci `task_occurrences` (kapitoly 12.2 a 12.3). Kód sdílí s událostmi:
  - smyčku přes horizonty (`index.horizon`, předchozí horizont, `index.fallback`; `ingest.rs:273–309`) vytáhnout do funkce, která dostane uzávěr „rozbal do `until`". Události i úkoly mají stejné chování u `TooExpensive`;
  - `unresolved` (`ingest.rs:313`) dostane kotvu a délku místo `&CalendarEvent`;
  - `series()` (`ingest.rs:352`) se rozdělí na stavbu `Series` z obecných částí a čtení patche podle druhu (událost: `start` a `duration`; úkol: člen kotvy a druhý člen pro délku);
  - `done` po výskytech: klíče výjimek se převedou přes `recurrence_id(Moment::Local(k), zone)` na `Timestamp` a vznikne mapa `rid → done`. Řádek bez záznamu bere `done` předlohy.
- **Korelace** u úkolů zůstává `None`. CalDAV skládá výjimky do jedné položky a Google úkoly opakování nemají, takže potlačení přes `items.uid` je nepotřebuje.
- **`extension`** (`ingest.rs:406`) dostane `kind: EntityKind` a podle něj deserializuje `CalendarEvent` nebo `CalendarTask`. `extend_index` (`jobs.rs:1466–1467`) předá `EntityView.kind`, který už čte. Bez toho by série úkolu selhala na parsování jako událost a nikdy by se neprodloužila.
- **Konfigurace se nemění:** `index_forward` (5 let), `index_row_limit` (50 000 na sérii), `window_forward` jako záložní horizont a `extend_every` platí pro oba druhy (`lib.rs:197–198`).
- **`redecode.rs`:** beze změny kódu. Přepočet spustí migrace z 12.4.

### 12.6 Čtecí API

`GET /v1/entities` (`read.rs:179`):

| Parametry | Chování |
| --- | --- |
| `from`, `to` (+ `kind`, `done`, `zone`, `collection`, `limit`, `after`, `ids_only`) | **rozsah**. `kind` je seznam oddělený čárkami z `event` a `task`; bez něj všechny druhy s výskyty (`event,task`). `contact` nebo `contact_group` v rozsahu je `400`. `done=true\|false` filtruje, bez něj vrací vše |
| `kind` bez `from` a `to` | **výpis** jako dnes: právě jeden druh, `event` je `400`. `kind=task` vrací všechny úkoly; jediná cesta k úkolům bez data |

- Dnes se `kind` vyhodnocuje před oknem (`read.rs:201`), takže `kind=event&from&to` končí chybou. Nově rozhoduje přítomnost `from` a `to`. Tvar `kind=event&from&to` z návrhu (`proposal.md:109`) tak začne fungovat.
- **Výskyt v odpovědi** dostane `"kind"` a `"done"`. Ostatní pole, kurzor `after` a `unindexed` (jen série požadovaných druhů) se nemění. Meze `limit` 1–1000 (`read.rs:31–32`) zůstávají.
- **Výkon v nejhorším případě:** denně opakovaný úkol založený před 3 lety s horizontem 5 let dá asi 2 900 řádků. B3t (K12d, 11.2) to měří: 250 denních a 250 týdenních otevřených sérií dá 536 149 řádků a `main.db` 137 MB. Mez řádků (50 000 na sérii) a `UNINDEXED_MAX` (10 000, `tenant.rs`) chrání stejně jako u událostí. Dotaz na rozsah čte jen řádky v okně, takže měsíc s 50 denními úkoly přidá asi 1 500 řádků.
- Dokumentace API: v `docs/architecture/proposal.md` (kapitola API) doplnit `kind` jako seznam, `done` a pole `kind` a `done` ve výskytu. Samostatný dokument API neexistuje.

### 12.7 Testy

- **Jednotkové (`musubi-engine/src/ingest.rs`):**
  - tabulka z 12.2: pět kombinací dat × čas, datum, IANA zóna, plovoucí čas;
  - `due < start`;
  - série s kotvou `start` i `due`;
  - výjimka posunutá přes `due`, dokončená výjimka (`done` jen u ní), `COMPLETED` na předloze (všechny `done`), zrušená výjimka chybí, zrušený úkol nemá řádky;
  - vlastní zóna `/TZID` dává stejné řádky jako IANA zóna;
  - nevyřešená zóna je v `unindexed`;
  - `TooExpensive` padá na záložní horizont;
  - `extension(Task, …)` od horizontu dává totéž co čerstvé rozbalení (vzor `custom_zone_indexes_and_extends_like_its_iana_zone`).
  - Golden snímky `codec_golden__tasks__{recurring,completed}.snap` přes pomocnou funkci podle `ical_rows` (`ingest.rs:725`), bez závislosti na `musubi-ical`.
- **Úložiště (`musubi-store-sqlite`):**
  - test migrace: soubor `MAIN_V2` s úkolem a meta `mapping:…:task:*` → `MAIN_V3`, úkol má `schema_version = 0`, meta řádky jsou pryč, události a jejich řádky beze změny, `done = 0`, `kind = 'event'`;
  - `range` s `kinds` a `done` přes stránky (bez duplicit, bez děr);
  - `unindexed` jen pro požadované druhy;
  - test počtu VM kroků (`task_rows_in_the_window_cost_an_event_range_nothing`, vzor `long_occurrence_does_not_widen_the_range_scan`): dotaz jen na události v okně s 1 500 a 15 000 řádky úkolů stojí stejně jako bez nich (odchylka pod 16 kroků celkem), dotaz na oba druhy projde po stránkách všechny řádky jednou a v pořadí.
- **Engine (`crates/musubi-engine/tests/cases`):**
  - `FakeProvider` s VTODO JSON přes testovací kodek → rozsah vrací úkoly;
  - změna `progress` přepíše `done`;
  - `extend_index` prodlouží sérii úkolu;
  - přepočet po migraci proběhne jednou, druhý start nedělá nic.
- **`musubi-syncd` e2e:**
  - `tests/redecode.rs`: tenant z K11 s úkoly bez řádků → start → `kind=task` vrací výskyty;
  - `tests/dav.rs` (falešný DAV): opakovaný VTODO s dokončenou výjimkou, `kind=event,task`, `done=false`;
  - `tests/radicale.rs`: totéž proti Radicale;
  - Google fake: úkol jen s datem je v okně dne v zóně `Europe/Prague`, mimo sousední den;
  - `tests/api.rs`: matice parametrů (`kind=contact&from&to` je 400, `kind=event` bez okna je 400, výchozí rozsah vrací oba druhy).
- **Konformační sada:** beze změny, adaptéry se nemění.
- **Benchmark:** B3t v `crates/musubi-testkit/src/bin/bench.rs` vedle B3. Falešný DAV: 4 950 událostí a 50 sérií jako B3, k tomu 5 000 úkolů (500 opakovaných denně a týdně, 1 000 bez data, 1 000 dokončených). Měří p99 pro `kind=event` (bez zhoršení proti B3, cíl ≤ 10 ms), `kind=event,task` a `kind=task&done=false`, a velikost `main.db`. Malé měřítko jde do `bench-smoke`.

### 12.8 K12

```
K11 ─ K12a úložiště ─┬─ K12b engine ─┬─ K12d důkaz
                     └─ K12c API ────┘
```

#### K12a. Úložiště

- **Cíl:** kapitola 12.4.
- **Crates:** `musubi-model` (`store`: `OccurrenceRow.done`, `OccurrenceView.kind` a `done`, `RangeQuery.kinds` a `done`), `musubi-store-sqlite` (`MAIN_V3`, `range`, `insert_occurrences` a `extend_occurrences` s `done`). Volající v `musubi-engine` a `musubi-syncd` se přizpůsobí jen tak, aby se přeložili: `kinds: vec![Event]`, `done: None`.
- **Hotovo:** migrace, filtr druhu a stavu, testy úložiště z 12.7.
- **Přijetí:**
  - starý soubor `MAIN_V2` se otevře, má verzi 3 a data podle 12.4; binárka s `MAIN_V2` ho odmítne (`SchemaTooNew`);
  - rozsah s `kinds = [Event]` vrací přesně totéž co před K12a (stávající testy úložiště beze změny výsledků);
  - test VM kroků z 12.7 má zapsaný výsledek a rozhodnutí R1 (filtr přes `items` stačí, nebo sloupec `kind` v `MAIN_V3`);
  - `contract_freeze` zelený.
- **Závisí na:** K11.

#### K12b. Engine

- **Cíl:** kapitoly 12.2, 12.3 a 12.5.
- **Crates:** `musubi-engine` (`ingest.rs`, `jobs.rs`); `musubi-recurrence` beze změny.
- **Hotovo:** `task_occurrences`, sdílená smyčka horizontů a `unresolved`, `extension` podle druhu, jednotkové testy a testy enginu z 12.7.
- **Přijetí:**
  - tabulka z 12.2 a stavy z 12.3 projdou testem;
  - událostí se netýká žádná změna výsledků (stávající testy `ingest.rs` a `k5.rs` beze změny očekávání);
  - `extend_index` nad tenantem se sérií úkolu i události prodlouží obě a nic nezaloguje jako chybu;
  - po migraci `MAIN_V3` přepočet úkolů proběhne jednou bez síťového volání a druhý start nic nepřepíše.
- **Závisí na:** K12a.
- **Souběžně:** K12c.

#### K12c. API

- **Cíl:** kapitola 12.6.
- **Crates:** `musubi-syncd` (`read.rs`); dokumentace API v `docs/architecture/proposal.md`.
- **Hotovo:** `kind` jako seznam v rozsahu, `done`, pole `kind` a `done` ve výskytu, rozlišení rozsahu a výpisu podle `from` a `to`, test `api.rs`.
- **Přijetí:**
  - rozsah bez `kind` vrací události i úkoly; s `kind=event` totéž co dnes;
  - `kind=event,task` vrací oba druhy v jednom řazení se stabilním kurzorem;
  - výpis `kind=task` beze změny;
  - neplatné kombinace jsou `400` se zprávou.
- **Závisí na:** K12a.
- **Souběžně:** K12b.

#### K12d. Důkaz

- **Cíl:** celé čtení úkolů v rozsahu přes `musubi-syncd` a změřená cena.
- **Hotovo:** e2e testy (falešný DAV, Radicale, Google fake, upgrade z K11 v `redecode.rs`), B3t v `bench.rs` a `bench-smoke`, čísla v 11.2.
- **Přijetí:**
  - opakovaný VTODO z Radicale je v rozsahu se správnými výskyty, posunutou výjimkou a `done` u dokončené výjimky;
  - Google úkol jen s datem je ve správném dni v zóně dotazu;
  - tenant z binárky K11 po startu nové binárky vrací úkoly v rozsahu;
  - B3t: `kind=event` p99 ≤ 10 ms a bez zhoršení proti B3, ostatní dotazy změřené a zapsané.
- **Závisí na:** K12b, K12c.

### 12.9 Rizika a podotázky

**Rizika**

- **R1, cena filtru druhu.** Dotaz jen na události projde i řádky úkolů v okně. Při stovkách denních úkolů to může přerazit p99 10 ms. Měří K12a (VM kroky) a K12d (B3t). Náprava je sloupec `occurrences.kind` s indexem s druhem na začátku, pouze uvnitř nevydaného `MAIN_V3`.
  - **Výsledek K12a:** s filtrem přes `items` přidal každý řádek úkolu v okně dotazu jen na události 14 VM kroků, v paměti asi 1,6 ms na 15 000 řádků.
  - **Výsledek K12d (B3t, soubor na disku):** s filtrem přes `items` stál `kind=event` za 30 dní 9,0–9,1 ms p99 proti 2,5 ms bez úkolů a za 7 dní 3,1 ms proti 0,8 ms. To je pod 10 ms, ale trojnásobné zhoršení proti B3. Okno 30 dní obsahuje asi 4 500 řádků úkolů z otevřených denních sérií.
  - **Rozhodnutí:** `MAIN_V3` dostane sloupec `occurrences.kind` a indexy s druhem na začátku (12.4). Dotaz jen na události pak řádky úkolů neprochází: test VM kroků ukazuje stejný počet kroků s 0, 1 500 i 15 000 řádky úkolů v okně a B3t dává `kind=event` za 7 dní 0,9–1,0 ms a za 30 dní 2,8–2,9 ms, stejně jako bez úkolů (11.2).
- **R6, pořadí K12a a K12b.** Binárka s `MAIN_V3` bez výpočtu výskytů úkolů (K12a bez K12b) by přepočet po migraci spotřebovala naprázdno a úkoly by zůstaly bez řádků, dokud se u poskytovatele nezmění. K12a a K12b se proto mergují hned po sobě, K12b na větvi K12a, a mezi nimi neběží build z `main` proti skutečnému tenantovi. Soubor tenanta, který otevřel build z `main` mezi #49 a K12d, má verzi 3 bez sloupce `kind` a jeho indexů. Migrace ho přeskočí a první zápis výskytů nebo rozsah přes jeden druh selže s chybou SQLite. Náprava je obnova zálohy z binárky K11, u vývojového tenanta jeho smazání.
- **R2, velikost indexu.** Otevřené denní série mají tisíce řádků za 5 let horizontu, stejně jako události. Kratší horizont pro úkoly by porušil rozhodnutí „stejně jako události", proto se jen měří (B3t, velikost `main.db`).
  - **Výsledek K12d (B3t):** 250 denních a 250 týdenních otevřených sérií úkolů dá 536 149 řádků výskytů proti 18 456 řádkům událostí. `main.db` má 137,0 MB proti 11,0 MB bez úkolů. Z toho asi 32 MB připadá na sloupec `kind` a indexy z R1 (105 MB před nimi). Rozsah `kind=event` tím nezpomalí (11.2). Kdyby velikost začala vadit, rozsah přes všechny druhy může jít přes indexy s druhem na začátku (čtyři větve `UNION ALL`) a `occurrences_time` s `occurrences_long` odpadnou; sloupec `kind` jako celé číslo zmenší i položky indexů.
- **R3, přepočet při přechodu.** Do konce přepočtu po startu `kind=task` neukáže všechno a nic to nesignalizuje (jen log). Dekódování VTODO zvládá asi 82 MB/s (D3), takže tisíce úkolů jsou otázka sekund.
- **R4, žádný záznam v žurnálu.** Když se změní jen index (kanonický tvar je stejný), `redecode` nic nežurnáluje (`tenant.rs:667`). Klient, který si drží rozsahy v mezipaměti, se o nových výskytech úkolů po přechodu nedozví ze SSE. Provozní poznámka: po přechodu načíst rozsahy znovu.
- **R5, různé chování klientů při dokončení opakovaného úkolu.** Thunderbird zapisuje výjimku s `RECURRENCE-ID`, staré Připomínky Apple (do iOS 12) kopírují a posouvají: dokončená kopie je nový prostředek s novým UID, `STATUS:COMPLETED` a bez `RRULE`, předloze se `DTSTART` a `DUE` posunou na další výskyt. Index ukazuje to, co je v datech. Kopie je jednorázový úkol s `done = true` v den dokončení, předloha má otevřené výskyty od dalšího dne. Rozsah s `done=false` je proto správný; historie výskytu N série S kopii nenajde, protože má jiné UID a žádné `recurrence_id`. Kopie se s předlohou nepáruje: párování podle názvu a data by bylo hádání a kopie je na serveru skutečný samostatný objekt. Tvar Apple je sekundární znalost; K13b ho živě ověřit nemohla, protože Připomínky od iOS 13 do CalDAV nezapisují a na účtu žádný VTODO od Applu nebyl ([live-k13.md](../research/phase2/live-k13.md) kap. 5). Živě ověřený je tvar s `RECURRENCE-ID`. Tvar Apple pokrývají fixture `apple_reminder.ics` v `musubi-ical` a e2e test v `tests/dav.rs`.

**Rozhodnuto 24. 11. 2026**

1. Rozsah bez `kind` vrací všechny druhy s výskyty. Zpětná kompatibilita odpovědi se nedrží, protože Musubi se podle nového API přepíše.
2. Datum bez času trvá celý den splatnosti, `[due, due + P1D)`.
3. Zrušené úkoly nemají řádky a rozsah je nevrací. Výpis je vrací dál.
4. Filtr „jen úkoly bez data" ve výpisu K12 nedělá. Klient je pozná podle chybějícího `start` a `due` ve výpisu `kind=task`. Přibude, až ho klient bude potřebovat.

### K13. Úkoly iCloudu

- **Cíl:** úkoly iCloudu ve stejném indexu a rozsahu jako ostatní úkoly (kapitola 12). Úkoly iCloudu jsou kolekce jen s VTODO na CalDAV; Připomínky od iOS 13 mají vlastní úložiště mimo CalDAV (návrh kapitola 2.6). Uživatel 24. 11. 2026 rozhodl, že je to další položka po K12 a nesmí se ztratit.
- **Přijetí:** opakovaný VTODO vytvořený přes CalDAV v kalendáři úkolů iCloudu je v rozsahu se správnými výskyty a `done`; to, že Připomínky (od iOS 13) do CalDAV nezapisují, je ověřené a zapsané.
- **Závisí na:** K12d.

```
K12d ─ K13a čtení kolekcí úkolů ─ K13b živá kontrola
```

#### K13a. Čtení kolekcí úkolů iCloudu

- **Crates:** `musubi-dav` (zjišťování a deskriptor), testy v `musubi-dav`, `musubi-testkit` (konformační sada), `musubi-syncd` a `musubi-ical`.
- **Hotovo:** profil `icloud` čte kolekce jen s VTODO jako `Task` a deskriptor `icloud` má `Task` (kapitola 5.4). Konformační sada na `dav-icloud` provádí i kroky s úkoly; tabulka (kapitola 8.1) se nemění. Falešný DAV v režimu `icloud` slouží opakovaný VTODO s výjimkami s `RECURRENCE-ID` i dvojici kopie a posunuté předlohy starých Připomínek (R5). Kontrakt v0 se nemění.
- **Přijetí:** zjišťování `icloud` vrací kolekce jen s VTODO jako `Task`; e2e test v `tests/dav.rs` dává pro oba tvary správné výskyty a `done`; `contract_freeze` zelený bez změny `v0.md`; `cargo test --workspace` a konformační job s Radicale zelené.

#### K13b. Živá kontrola

- **Potřebuje:** K13a v `main`, heslo pro aplikace a souhlas uživatele se zápisy do jeho Apple ID (jen do objektů, které skript založí a na konci smaže).
- **Hotovo:** proti iCloudu ověřené čtení, delta (změna a smazání) a prošlý token na kalendáři úkolů; opakovaný VTODO po obou tvarech dokončení; negativní kontrola, že úkol z aplikace Připomínky na CalDAV nepřijde. Zjištění v `docs/research/phase2/live-k13.md`, anonymizované fixtures v `crates/musubi-testkit/fixtures/dav/icloud-k13/`.
- **Přijetí:** přijetí K13 je splněné; odchylky se opraví jako data profilu nebo podmíněnou opravou kodeku (dokončený VTODO s `COMPLETED` bez `STATUS`), nikdy změnou kontraktu.
- **Výsledek (25. 11. 2026, [live-k13.md](../research/phase2/live-k13.md)):** splněno bez změny kódu. `MKCALENDAR` jen s VTODO prošel, syncd kolekci načetl do 2 s jako `task`, rozsah dal správné výskyty a `done` (dokončená výjimka jen ve svůj den, posunutá ve svůj nový čas, datum bez času celý den, úkol bez data jen ve výpisu). Delta (změna a smazání) za 30 s v aktivní úrovni, prošlý token `403 valid-sync-token`. Úkol z Připomínek na CalDAV nepřišel. `COMPLETED` bez `STATUS` iCloud ukládá beze změny a čte se jako `done = false`; od skutečného klienta se ale neobjevil, takže podmíněná oprava kodeku se nedělá. Strukturní značka seznamu „Reminders ⚠️“ se nenašla (účet žádný takový seznam nemá), nic se tedy neskrývá.
