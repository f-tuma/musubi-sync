# Fáze 3: živá kontrola zápisů přes `musubi-syncd` (K11)

Stav: hotovo kromě RSVP a změny času organizátorem (vynecháno, čeká na K8) · datum: 2026-12-11 · plán: [K11](../../plan/phase3.md#k11-živá-kontrola-fáze-3-spouští-koordinátor)

## 1. Otázka

Projde celý `musubi-syncd` zápisy proti skutečnému Googlu (Calendar, Tasks, People) a iCloudu (CalDAV, CardDAV)? Konkrétně: vytvoření, úprava a smazání pro každý druh; konflikt vzniklý změnou u poskytovatele mezi přijetím a doručením; nejisté vytvoření (odpověď poskytovatele se ztratí); doba „zápis potvrzený poskytovatelem“ (medián a p95 z aspoň 50 zápisů na poskytovatele).

## 2. Metoda a omezení

- 2026-12-11, `musubi-syncd` z `main` (`9ef217d`), sestavení `--release`. Samostatná instance s prázdným datovým adresářem, veřejně přes Tailscale Funnel (návrat OAuth), jako K10. Konfigurace jako u K10, navíc `google.requests_per_minute: 60` (syncd posílá Googlu nejvýš 1 požadavek za sekundu) a `sync.rediscover_every: 60`.
- Google: stávající testovací účet (`owner@example.com`), připojený přes `POST /v1/accounts` a souhlas v prohlížeči. Scope určuje kód (`oauth.rs`, `SCOPES`): `calendar.readonly`, `calendar.events`, `tasks`, `contacts`. iCloud: Apple ID uživatele s heslem pro aplikace, `POST /v1/accounts/dav` s profilem `icloud`. Oba účty byly do 2 minut `active` s úplným pokrytím.
- Zápisy dělal **Musubi** (`POST /v1/mutations?wait=primary`), a to jen do kolekcí, které kontrola sama založila: Google kalendář a seznam úkolů `musubi-k11-<tag>`, iCloud kalendáře `musubi-k11-<tag>-ev/` (VEVENT) a `musubi-k11-<tag>-td/` (VTODO). Kontakty šly do kontaktů Googlu a do jediného adresáře iCloudu `card/` (jiný založit nejde, T14 3.1), vždy s `FN` `musubi-k11-<tag>-…`. Kolekce založil skript, protože syncd ve fázi 3 kolekce nezakládá. Skript měl vlastní token Googlu (druhý souhlas; `calendar.app.created`, `tasks`, `contacts`), protože `calendar.events` kalendář založit nedovolí.
- Řídicí skript v Pythonu (jen stdlib) mimo repozitář. Hesla a tokeny četl ze souborů 0600, nikdy z argumentů. Každý založený objekt zapsal do stavového souboru, než s ním dál pracoval. Vlastní požadavky skriptu u poskytovatele šly nejvýš jednou za sekundu. Události byly bez účastníků.
- Pozdržené doručení: `main` nemá zvláštní ladicí přepínač „pozdrž doručení“. Použil se testovací bod pádu `deliveries-committed` (feature `crash-points`, týž jako v `crash_replay`): krok 1 promítnutí je zapsaný, doručení ještě nezačalo a vlákno stojí. Binárka s `crash-points` běžela jen při nastaveném bodu, jinak běžela běžná.
- Nejisté vytvoření: u Googlu šly požadavky přes loopback proxy (`api_base`, `tasks_api_base` a `people_api_base` na `http://127.0.0.1:…`). Proxy vytvoření předala Googlu, přečetla jeho odpověď a pak spojení se syncd zavřela bez odpovědi. U iCloudu proxy nejde bez změny kódu (klient DAV má `no_proxy()`, vlastní resolver a pevné vstupy iCloudu s absolutními adresami partition hostů). Proto se tam syncd zabil (`kill -9`) na bodu `acceptlog-before-write:3`. U osamělého vytvoření je třetí zápis accept logu záznam `Outcome`, tedy až po odpovědi iCloudu.
- Žádné `429` ani `503`, žádný `Retry-After` (log syncd i proxy).

## 3. Vytvoření, úprava, smazání

Čas je od `POST` po odpověď `200` se stavem mutace (`wait=primary`). Sloupec „u poskytovatele“ je čtení skriptem po každém kroku.

| cíl | vytvoření | úprava | smazání | u poskytovatele |
| --- | --- | --- | --- | --- |
| Google událost | **`failed rejected`** (4,7 s), viz 8.1 | `synced` 2,8 s | `synced` 0,4 s | úprava vidět; po smazání `cancelled` |
| Google úkol | `synced` 4,2 s | `synced` 1,5 s | `synced` 1,0 s | název po každém kroku sedí, po smazání pryč |
| Google kontakt | `synced` 3,2 s | `synced` 1,8 s | `synced` 1,3 s | totéž |
| iCloud událost | `synced` 0,9 s | `synced` 0,9 s | `synced` 0,5 s | totéž |
| iCloud úkol (VTODO) | `synced` 0,7 s | `synced` 0,7 s | `synced` 0,4 s | totéž |
| iCloud kontakt | `synced` 0,6 s (až s pořadím jména podle 8.2) | `synced` 0,7 s | `synced` 0,6 s | totéž |

Událost Googlu, která se přes syncd vytvořit nedala, založil pro úpravu, smazání a konflikt skript (bez klientského `id`). Syncd ji načetl za 47 s (aktivní úroveň) a úprava i smazání pak prošly.

## 4. Konflikt mezi přijetím a doručením

Postup pro každý cíl: objekt `synced` → start binárky s `MUSUBI_CRASH_AT=deliveries-committed:1` → úprava názvu na `…-ours` (`202`) → značka bodu pádu → `kill -9` → změna názvu u poskytovatele na `…-theirs` (Google `PATCH` / People `updateContact`, iCloud `GET` a `PUT` s `If-Match`) → start běžné binárky.

| cíl | změna u poskytovatele | mutace nakonec | `/v1/conflicts` | entita a poskytovatel |
| --- | --- | --- | --- | --- |
| Google událost | `200` | `synced` | `title`: ours `…-ours`, theirs `…-theirs` | `…-theirs` |
| Google úkol | `200` | `synced` | `title` totéž | `…-theirs` |
| Google kontakt | `200` | `synced` | `name` totéž | `…-theirs` |
| iCloud událost | `204` | `synced` | `title` totéž | `…-theirs` |
| iCloud úkol | `204` | `synced` | `title` totéž | `…-theirs` |
| iCloud kontakt | `204` | `synced` | `name` totéž | `…-theirs` |

- Ve všech šesti případech se zápis poskytovatele nepřepsal. Naše hodnota skončila v `conflicts` a entita i poskytovatel se shodují. Kopie ani ztracený zápis nevznikly.
- Kontrola neodlišila, jestli konflikt přišel jako `412` / People `400 FAILED_PRECONDITION` při doručení, nebo jestli dotaz po startu načetl změnu dřív a doručení už jen přepočítalo patch (obojí končí sloučením). Log na úrovni `info` to neukazuje a `attempts` je v obou případech `1`.
- Během obnovy vracel `GET /v1/mutations/{id}` stav **`sent`**, který v OpenAPI (`Delivery`) chybí (8.4).

## 5. Nejisté vytvoření

| cíl | způsob | co se stalo | výsledek | objektů u poskytovatele |
| --- | --- | --- | --- | --- |
| Google úkol | proxy zahodila odpověď na `tasks.insert` (`200` od Googlu) | `locate` přes výpis seznamu | `synced` za 8,1 s, 1 pokus | 1 |
| Google kontakt | proxy zahodila odpověď na `createContact` (`200`) | `locate` přes `clientData` | `synced` za 4,5 s, 1 pokus | 1 |
| Google událost | nezkoušeno, vytvoření selže vždy (8.1) | | | |
| iCloud událost (2×) | `kill -9` před záznamem `Outcome` | po startu `locate` (`GET` jména) | `synced`, 1 pokus | 1 (byl tam už při zabití) |
| iCloud úkol (2×) | totéž | totéž | `synced` | 1 |
| iCloud kontakt | totéž | totéž | `synced` | 1 |

Duplicita nevznikla, mutace nezůstala `uncertain` a nepotřebovala `resolve`. Syncd zalogoval `Google write answer lost` (`WARN`) a pokračoval přes `locate`.

## 6. Zápis potvrzený poskytovatelem (latence)

51 zápisů na poskytovatele (17 vytvoření, 17 úprav, 17 smazání), střídavě Google a iCloud, jeden zápis na poskytovatele za 3 s, každý `POST /v1/mutations?wait=primary`. Vzorek je čas klienta od odeslání po `200` se `synced`. Všech 102 zápisů skončilo `synced`. Google jen úkoly a kontakty (vytvoření události nejde, 8.1). p95 je podle nejbližšího pořadí.

| poskytovatel, druh | vzorků | medián | p95 | min | max |
| --- | --- | --- | --- | --- | --- |
| **Google celkem** | 51 | **1 283 ms** | **2 389 ms** | 190 | 8 673 |
| Google úkoly | 27 | 334 | 2 337 | 190 | 2 389 |
| Google kontakty | 24 | 1 658 | 7 710 | 1 268 | 8 673 |
| **iCloud celkem** | 51 | **558 ms** | **783 ms** | 413 | 929 |
| iCloud události | 18 | 694 | 929 | 420 | 929 |
| iCloud úkoly | 18 | 683 | 779 | 413 | 779 |
| iCloud kontakty | 15 | 512 | 566 | 471 | 566 |

- Brána Z2 (p95 pod 1 s, medián pod 400 ms; plán 12.2) živě **neplatí** ani pro jednoho poskytovatele. iCloud má p95 pod sekundou, ale medián 558 ms. Google je nad oběma mezemi kvůli kontaktům.
- Výhrady: Google šel přes pacer syncd s 60 požadavky za minutu, takže zápis mohl čekat až 1 s za dotazem. Zápis People je jeden kontakt na účet najednou (O8) a nese dočtení. iCloud je `PUT` a `GET` (odpověď na `PUT` nemá tělo, T14). Falešná odezva Z2 (150 ± 50 ms na požadavek) je pod naměřenou: jeden zápis do iCloudu trvá 400–900 ms, úkol Googlu kolem 300 ms.

## 7. Úklid

Všech 58 entit, které K11 založila, smazal syncd. Zbytky skript hledal podle jména u poskytovatele a nenašel žádné. Kalendáře iCloudu byly prázdné a smazané (`204`). Seznam úkolů Googlu je `404`. Kalendář Googlu vracel po `204` ještě asi minutu `200` a opakované `DELETE` dalo nejdřív `400`, pak `404` (eventual consistency jako v T13 7). Konečné ověření: Google kalendář i seznam `404`, žádný seznam úkolů ani kontakt `musubi-k11`. iCloud: v calendar home ani v `card/` nic s `musubi-k11`. Tenant smazaný (`204`), syncd zastavený, Funnel vypnutý.

## 8. Odchylky (nové úkoly)

### 8.1 Vytvoření události Googlu vždy selže — **vysoká**, opraveno v #86 (ověřeno živě, 10.2)

`events.insert` od syncd nese klientské `id` (base32hex) **a zároveň** `iCalUID` (z `uid`, `crates/musubi-google/src/encode.rs`, tabulka: „`uid` (create only) → `iCalUID`“). Google odpoví `400`, `reason: invalid`, „Invalid resource id value.“, a mutace skončí `failed rejected`. Zkouška skriptem v kalendáři K11:

| tělo `events.insert` | odpověď |
| --- | --- |
| `id` + `iCalUID` (tvar ze syncd, i s jednoduchým `iCalUID`, i s `iCalUID == id`) | `400` Invalid resource id value |
| jen `id` | `200` |
| jen `iCalUID` | `200` |

T13 zkoušela `id` bez `iCalUID`, proto to neodhalila. Falešný Google kombinaci přijímá (`iCalUID` si nastaví sám, `crates/musubi-testkit/src/google.rs`). Bez `uid` mutace skončí `422 unsupported_field` se seznamem `duration, start, timeZone, title`, což je zavádějící hlášení (8.5). **Úkol:** při vytvoření s klientským `id` `iCalUID` neposílat. `uid` pak bude `<id>@google.com`, tedy jiné než požadované, a kontrakt musí říct, jestli je to v pořádku. Druhá možnost: bez `id` a `locate` přes `iCalUID`. Falešný Google má kombinaci odmítat `400`. Blokuje K12, protože jde o změnu chování zápisu.

**Rozhodnutí (PR #86):** vytvoření posílá jen `id`. `uid` entity zůstává hodnota klienta, uložená v soukromé vlastnosti `extendedProperties.private["musubi.uid"]`, kterou kodek čte před `iCalUID`. Skutečné `iCalUID` u Googlu (pozvánky, export ICS, kopie účastníků) je `<id>@google.com`.

### 8.2 Pořadí složek jména se u kodeků liší — **střední**, opraveno v #87 (ověřeno živě, 10.5)

Kontakt s `name.components` v pořadí `given`, `surname` (přirozené pořadí JSContact) vytvoří People, ale CardDAV ho odmítne: `failed unsupported`, „the patched body does not decode to the patched card“ (`musubi-ical/src/vcard/write.rs`; `N` se dekóduje od příjmení, `vcard.rs`). Pořadí `surname`, `given` projde na CardDAV, ale People ho odmítne: „the body does not decode to the patched item“ (`musubi-google/src/encode.rs`; People dekóduje od křestního, `people.rs`). Jedno tělo tedy nejde zapsat k oběma poskytovatelům. **Úkol:** porovnání po zakódování nemá záviset na pořadí složek, které formát neumí uložit (nebo kodek pořadí normalizuje při `project`). Plus test se strukturovaným jménem v obou pořadích proti oběma kodekům.

### 8.3 Konflikt v pořádku, cesta neověřená — **nízká**, rozlišitelné po opravě

Viz 4: výsledek je správný, ale nevíme, jestli doručení dostalo `412` / `400 FAILED_PRECONDITION`, nebo jestli dotaz po startu byl dřív. **Úkol:** při příští živé kontrole držet dotazování (nebo logovat výsledek `apply` na úrovni `debug`), aby se cesta „`Conflict` z `apply`“ ověřila živě.

**Oprava:** cestu ukazují dvě věci. `deliveries[].attempts` je `2`, když `Conflict` vrátil zápis (po sloučení jde druhý `Sent`), a `1`, když konflikt našlo čtení dřív; test `a_task_write_is_one_request_unless_an_insert_moved_the_task` (`crates/musubi-syncd/tests/write.rs`) to hlídá u úpravy i smazání. Doručení navíc loguje na úrovni `debug` výsledek každého zápisu (`write answered`, `outcome = conflict`, bez obsahu objektu). Živé ověření zbývá na příští kontrolu (9).

### 8.4 Stav mutace `sent` chybí v OpenAPI — **nízká**, opraveno

`GET /v1/mutations/{id}` vrací `state: "sent"` (i v `deliveries[].state`), `openapi.yaml` (`Delivery`) ho nezná. **Úkol:** doplnit do schématu a do popisu `wait`, nebo stav zvenku mapovat na `pending`.

**Oprava:** mutace má vlastní schéma `DeliveryState` se všemi stavy doručení (`pending`, `sent`, `synced`, `conflict`, `failed`, `uncertain`, `cancelled`; chybělo i `cancelled`). `Delivery` zůstává souhrnem umístění. Popis `wait` říká, že doručení skončilo, pokud není `pending` ani `sent`. Test `openapi_lists_every_delivery_state` (`crates/musubi-syncd/tests/api.rs`) porovná obě výčtová schémata s typy `musubi-model`.

### 8.5 Zavádějící `422` u vytvoření události bez `uid` — **nízká**, opraveno

Vytvoření události bez `uid` odpoví `422 unsupported_field` se všemi poli (`duration, start, timeZone, title`) místo hlášení, že chybí `uid`. **Úkol:** chybu přesně pojmenovat, nebo `uid` doplnit.

**Oprava:** příčina byla v `musubi-engine` (`merge.rs`): dokument, který nešel přečíst jako entita svého druhu, hlásil totéž co pole, které by kanonická podoba zahodila. Teď odpoví `422 invalid_document` a `message` pole jmenuje (``invalid document: missing field `uid` ``, u špatného typu `title: invalid type: …`). `unsupported_field` zůstává pro pole, které cíl neuloží. `uid` se nedoplňuje: je to štítek klienta (kontrakt, kapitola 2). Testy `an_invalid_document_names_its_field` (`merge.rs`) a vytvoření bez `uid` v `crates/musubi-syncd/tests/write.rs`.

### 8.6 Odmítnutý push se po restartu zkouší znovu — **nízká**, záměr, ne chyba

Kalendář svátků odmítá push (`400 pushNotSupportedForRequestedResource`) a engine ho má zkusit znovu za 24 h. Každý restart (9 během K11) ho ale zkusil hned znovu, takže odklad žije jen v paměti. Neškodí, jen 1 požadavek navíc na restart.

**Rozhodnutí:** chování zůstává a je popsané u `PUSH_RETRY` (`crates/musubi-engine/src/jobs.rs`). Všechny odklady za běhu (odmítnutý push, jen úplné čtení po `DELTA_RETRY`, odklad úloh) žijí v paměti. Uložit tento by chtělo nový sloupec nebo stav kanálu v úložišti a migraci kvůli jednomu požadavku na kolekci a start. Start se navíc hned dozví, že poskytovatel push už povolil.

## 9. Živě neověřeno

- RSVP a změna času organizátorem: vynecháno, čeká na K8 (druhý účet).
- ~~Vytvoření události Googlu přes syncd a nejisté vytvoření události Googlu (8.1)~~: ověřeno v 10.2 a 10.4.
- Cesta `Conflict` přímo z `apply` (8.3); příští kontrola ji pozná podle `attempts` `2` u konfliktu nebo podle logu `debug` `write answered`.
- Nejisté **smazání** a nejistá **úprava** (zkoušelo se jen vytvoření); `uncertain` s kandidáty a `POST /v1/mutations/{id}/resolve`.
- `429`/`503`/`Retry-After` při zápisu (nenastaly).
- ~~Latence bez pacingu 1 req/s u Googlu~~: změřeno v 10.6.
- Opakující se události přes syncd: u Googlu ověřena série a jedna upravená instance (10.3); `EXDATE`, přesun instance a iCloud zůstávají neověřené. Skupiny kontaktů.

## 10. Opakovaná kontrola (po #86, #87)

### 10.1 Metoda

- 2026-12-11 večer, `musubi-syncd` z `main` (`6facc81`, obsahuje #86 a #87), sestavení `--release`, nový prázdný datový adresář, nový tenant, Funnel jako předtím.
- `google.requests_per_minute` tentokrát **výchozí** (bez testovacího limitu 60/min z kapitol 3–6). Ostatní konfigurace i pravidla stejná: zápisy jen do objektů `musubi-k11-<tag>-…` v kolekcích, které kontrola založila; vlastní požadavky skriptu nejvýš 1/s.
- Token skriptu z první části šel obnovit, druhý souhlas nebyl potřeba. Google účet byl po souhlasu `active` za necelé 4 minuty od zápisu odkazu.
- Pro rozpad latence byla loopback proxy upravena: drží spojení ke Googlu otevřené (jako pool klienta syncd) a u každého požadavku loguje čas od odeslání po přečtení odpovědi bez TLS handshaku (`up`).

### 10.2 Vytvoření události Googlu přes syncd (8.1)

| krok | výsledek |
| --- | --- |
| vytvoření | `synced`, 289 ms, žádné `400` |
| u Googlu | událost existuje, název sedí, `extendedProperties.private["musubi.uid"]` = požadované `uid`, `iCalUID` = `<id>@google.com` |
| entita | `canonical.uid` = požadované `uid` |
| opětovné načtení | skript změnil `description` u Googlu; syncd změnu načetl za 54 s (rev se zvýšila), `uid` entity se nezměnilo |
| úprava | `synced` 588 ms, `musubi.uid` u Googlu zůstalo |
| smazání | `synced` 351 ms, u Googlu `cancelled` |

**8.1 je opravené.**

### 10.3 Série a upravená instance (otevřená otázka z 8.1)

Série `FREQ=WEEKLY;COUNT=3` vytvořená přes syncd (`synced` 390 ms, u Googlu `RRULE` a `musubi.uid`), pak `recurrenceOverrides` s novým názvem pro druhý výskyt přes syncd (`synced` 837 ms).

- Google **zkopíroval** `extendedProperties.private` na všechny tři instance, i na tu upravenou. `musubi.uid` na nich je `uid` série a `iCalUID` instancí je stejné jako u série. Upravená instance má nový název a ostatní dvě jsou beze změny.
- V syncd je upravený výskyt samostatná entita (výjimka; `/v1/entities` vrací tři výskyty, prostřední s jinou entitou a s `recurrence_id`) a `canonical` série `recurrenceOverrides` nenese. To odpovídá testu `write.rs` proti falešnému Googlu („the exception's own entity; the series no longer carries the override“). `uid` série zůstalo stabilní i po opětovném načtení (rev 3 → 4).
- Smazání série přes syncd: `synced`, u Googlu jsou všechny tři instance `cancelled` a entita výjimky zmizela z výpisu.

Kód tedy nemusí počítat s instancí bez `musubi.uid` (komentář v `encode.rs` „an instance may lack the series' private `musubi.uid`“ je na živém Googlu zbytečně opatrný). Neškodí to, protože porovnání výskytů `uid` ignoruje. Zkoušela se jen změna názvu, ne přesun času.

### 10.4 Nejisté vytvoření události Googlu

Proxy zahodila odpověď na `events.insert` (Google odpověděl `200`). Syncd zalogoval `Google write answer lost` a hned zkusil `GET events/{id}` s rezervovaným `id` (`200`). Mutace skončila `synced` za 776 ms na první pokus, s jedním objektem u Googlu (hledáno přes `privateExtendedProperty=musubi.uid=…`).

### 10.5 Smoke ostatních cílů a pořadí jména (8.2)

Kontakty tentokrát u **obou** poskytovatelů v pořadí `[given, surname]` (dřív by CardDAV odmítl).

| cíl | vytvoření | úprava | smazání |
| --- | --- | --- | --- |
| Google úkol | `synced` 276 ms | `synced` 369 ms | `synced` 315 ms |
| Google kontakt | `synced` 1 790 ms | `synced` 1 773 ms | `synced` 362 ms |
| iCloud událost | `synced` 804 ms | `synced` 667 ms | `synced` 530 ms |
| iCloud úkol | `synced` 667 ms | `synced` 664 ms | `synced` 418 ms |
| iCloud kontakt | `synced` 638 ms | `synced` 549 ms | `synced` 520 ms |

Po každém kroku skript přečetl objekt u poskytovatele a název seděl. **8.2 je opravené.**

### 10.6 Latence: poskytovatel a jádro

Tři měření, všechna se stejnými pravidly jako kapitola 6: 51 zápisů na poskytovatele, jeden zápis za 3 s na poskytovatele, střídavě, `wait=primary`. Google tentokrát s událostmi, úkoly i kontakty po třetinách.

1. **Přímo** (syncd ke Googlu i iCloudu bez proxy): hlavní čísla.
2. **Přes proxy** (jen Google): stejný běh, proxy u každého požadavku změřila čas u Googlu. Jádro = celkový čas − součet `up` požadavků zápisu, které proběhly uvnitř okna zápisu (dotazování seznamů se nepočítá).
3. **Surově ze skriptu** (bez syncd): stejné tvary požadavků jako syncd na teplém spojení, 6× pro každý cíl a operaci. U iCloudu `PUT` a `GET` pro vytvoření a úpravu, `DELETE` pro smazání (tvar ze T14). Jádro iCloudu = syncd − surový čas, protože proxy před DAV klienta nejde (kapitola 2).

Všech 204 zápisů přes syncd skončilo `synced`, 108 surových požadavků `2xx`. Žádné `429` ani `503`. p95 je podle nejbližšího pořadí.

| | vzorků | medián | p95 | max |
| --- | --- | --- | --- | --- |
| **Google přes syncd (přímo)** | 51 | **365 ms** | **1 719 ms** | 1 789 |
| Google události | 18 | 358 | 830 | |
| Google úkoly | 18 | 311 | 793 | |
| Google kontakty | 15 | 1 610 | 1 789 | |
| **iCloud přes syncd** | 51 | **560 ms** | **774 ms** | 784 |
| iCloud události | 18 | 688 | 761 | |
| iCloud úkoly | 18 | 686 | 784 | |
| iCloud kontakty | 15 | 516 | 586 | |

Rozpad Googlu (běh přes proxy: celkem medián 437 ms, p95 1 681 ms):

| Google | celkem medián / p95 | u Googlu medián / p95 | jádro medián / p95 |
| --- | --- | --- | --- |
| vše | 437 / 1 681 | 389 / 1 661 | **14 / 139** |
| události | 438 / 819 | 390 / 805 | 12 / 162 |
| úkoly | 292 / 1 635 | 261 / 771 | 20 / 864 |
| kontakty | 1 649 / 1 691 | 1 607 / 1 677 | 42 / 81 |

Tvary požadavků podle proxy: událost `POST events`, `PATCH events/{id}`, `DELETE events/{id}`; kontakt `POST people:createContact`, `PATCH …:updateContact`, `GET` + `DELETE`; úkol `POST tasks`, `DELETE tasks/{id}` a úprava jako `PATCH` + `GET` + `PATCH` (5 ze 6). Vysoké p95 jádra u úkolů (864 ms) dělá jediný vzorek: úprava úkolu se třemi požadavky a jeden zápis souběžný s `rediscover`.

Surový čas poskytovatele ze skriptu (medián, ms):

| | vytvoření | úprava | smazání |
| --- | --- | --- | --- |
| Google událost | 363 | 655 | 356 |
| Google úkol | 205 | 292 | 237 |
| Google kontakt | 1 669 | 1 655 | 269 |
| iCloud událost (`PUT` + `GET`) | 673 | 682 | 427 |
| iCloud úkol | 724 | 667 | 452 |
| iCloud kontakt | 469 | 501 | 284 |

U iCloudu je `PUT` kolem 435 ms a `GET` kolem 225 ms (medián). Syncd proti surovému času u iCloudu: vytvoření 705 proti 673, úprava 685 proti 663, smazání 467 proti 418, tedy **jádro asi 20–50 ms** na zápis.

Shrnutí:

- Čas zápisu skoro celý tvoří poskytovatel. Jádro přidá medián kolem 15 ms (Google, změřeno) až 50 ms (iCloud, rozdílem). Kontakt People trvá u Googlu sám 1,6–1,7 s, a proto se p95 Googlu drží kolem 1,7 s bez ohledu na syncd.
- Bez testovacího limitu 60/min klesl medián Googlu z 1 283 ms (kapitola 6) na 365 ms. p95 z 2 389 na 1 719 ms. Část rozdílu je i jiný mix (kapitola 6 neměla události).
- Brána Z2 (medián pod 400 ms, p95 pod 1 s) živě: Google medián **splňuje**, p95 **ne** (kvůli People). iCloud **nesplňuje** ani medián, protože jeden zápis jsou dva požadavky po 200–450 ms. Ani nulové jádro by Z2 živě nesplnilo.

### 10.7 Nové znění Z2, přijato (`docs/plan/phase3.md`, kapitola 12.2)

Vlastník znění přijal; je v plánu 12.2 a benchmark `z2.rs` ho měří. Z2 dřív měřilo celkový čas proti falešným serverům s odezvou 150 ± 50 ms na požadavek. Živě je ale celkový čas věcí poskytovatele: jeden zápis do iCloudu jsou dva požadavky po 200–450 ms a zápis People trvá 1,6–1,7 s. Brána proto měří to, co ovlivní jádro:

> | Z2 | režie jádra u zápisu potvrzeného poskytovatelem: od `POST` po `synced` minus čas, který požadavky zápisu strávily u (falešného) poskytovatele. Falešný Google a falešný DAV s odezvou podle K11 (Calendar 350 ms, Tasks 250 ms, People zápis 1 600 ms, DAV `PUT` 450 ms a `GET` 220 ms, vše ± 20 %), počet požadavků na zápis se hlásí zvlášť | **režie p95 pod 150 ms, medián pod 50 ms; nejvýš 2 požadavky na vytvoření nebo úpravu a 1 (Google) nebo 2 (People) na smazání** (brána fáze 3) |

> Doplňkové, ne brána: živý celkový čas z K-kontroly (K11 10.6: Google medián 365 ms a p95 1,7 s, iCloud medián 560 ms a p95 0,8 s) se hlásí u každé živé kontroly a sleduje proti předchozí.

Důvody přijetí: (1) Režie jádra je jediná část, kterou může změnit kód; K11 ji naměřila na 14 / 139 ms (Google) a asi 20–50 ms (iCloud). (2) Počet požadavků je druhá věc, kterou jádro ovládá. Úprava úkolu dnes posílá tři požadavky (`PATCH` + `GET` + `PATCH`) a hlídání počtu to zachytí. (3) Odezvy falešných serverů podle živých čísel nahradily poznámku „neověřeno, jaká odezva je realistická“.

### 10.8 Úklid

Syncd smazal všech 77 entit z této kontroly, surové objekty skriptu se mazaly hned (všechny `2xx`). Kalendáře iCloudu `-ev` a `-td` byly prázdné a smazané (`204`), seznam úkolů Googlu je `404`. Kalendář Googlu vracel po `204` ještě přes dvě minuty `200`. Opakované `DELETE` dalo `400`, pak `GET` `404` (stejně jako v kapitole 7). Konečné ověření u poskytovatelů: žádný kalendář, seznam úkolů ani kontakt Googlu s `musubi-k11`; v calendar home iCloudu ani v `card/` nic s `musubi-k11`. Tenant smazaný (`204`), syncd i proxy zastavené, Funnel vypnutý (tailnet služby `:4100` a `:8443` beze změny).

### 10.9 Nové poznatky

- **Úprava úkolu Googlu posílá tři požadavky** (`PATCH` + `GET` + `PATCH`, 5 z 6 vzorků přes proxy) — **nízká**. Zápis je správný, ale stojí dvojnásobek času. **Úkol:** zjistit, proč druhý `PATCH` (pravděpodobně `status`/`completed` nebo dočtení po zápisu) a jestli jde sloučit.

  **Příčina (dohledáno po kontrole):** první `PATCH` dostal `412` (log proxy: u všech pěti úkolů se třemi požadavky `PATCH 412`, `GET 200`, `PATCH 200`). Kontrola nejdřív vytvořila šest úkolů a pak je ve stejném pořadí upravila. Google vkládá nový úkol nahoru a všem sourozencům na nejvyšší úrovni přečísluje `position`, čímž se jim změní etag, ale ne `updated` (Google issue [132432317](https://issuetracker.google.com/issues/132432317)), takže je čtení s `updatedMin` nevrátí a syncd drží zastaralý etag až do vlastního zápisu nebo úplného čtení. Uspěl napoprvé jen poslední vytvořený úkol, pod který už nic nepřibylo. Smazání šla od nejstaršího (spodního) úkolu, nikoho neposunula a prošla napoprvé. Doručení tedy jen správně zpracovalo konflikt (`412` → načtení → sloučení → nový `PATCH`). **Rozhodnutí vlastníka:** chování zůstává; jeden požadavek bez `If-Match` by riskoval přepsání cizí změny, `GET` před každým zápisem by stál dva požadavky vždy. Falešný Google teď přečíslování napodobuje a test `a_task_write_is_one_request_unless_an_insert_moved_the_task` (`crates/musubi-syncd/tests/write.rs`) hlídá oba tvary úpravy i smazání: jeden požadavek, nebo tři po vložení jiného úkolu.
- Komentář v `encode.rs` o instanci bez `musubi.uid` (10.3) živě neplatí; jen informace, bez úkolu.

## 11. Dopad

Zápisová cesta (přijetí, promítnutí, doručení, konflikt, `locate` po ztracené odpovědi i po pádu) funguje živě u Tasks, People, CalDAV i CardDAV. Kopie ani ztracený zápis nevznikly. 8.1 a 8.2 jsou opravené a živě ověřené (kapitola 10), takže K12 už neblokují. Z2 je živě nad cílem, ale skoro celý čas tvoří poskytovatel; nové znění, přijaté, je v 10.7.
