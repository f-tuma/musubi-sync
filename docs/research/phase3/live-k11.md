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

### 8.1 Vytvoření události Googlu vždy selže — **vysoká**

`events.insert` od syncd nese klientské `id` (base32hex) **a zároveň** `iCalUID` (z `uid`, `crates/musubi-google/src/encode.rs`, tabulka: „`uid` (create only) → `iCalUID`“). Google odpoví `400`, `reason: invalid`, „Invalid resource id value.“, a mutace skončí `failed rejected`. Zkouška skriptem v kalendáři K11:

| tělo `events.insert` | odpověď |
| --- | --- |
| `id` + `iCalUID` (tvar ze syncd, i s jednoduchým `iCalUID`, i s `iCalUID == id`) | `400` Invalid resource id value |
| jen `id` | `200` |
| jen `iCalUID` | `200` |

T13 zkoušela `id` bez `iCalUID`, proto to neodhalila. Falešný Google kombinaci přijímá (`iCalUID` si nastaví sám, `crates/musubi-testkit/src/google.rs`). Bez `uid` mutace skončí `422 unsupported_field` se seznamem `duration, start, timeZone, title`, což je zavádějící hlášení (8.5). **Úkol:** při vytvoření s klientským `id` `iCalUID` neposílat. `uid` pak bude `<id>@google.com`, tedy jiné než požadované, a kontrakt musí říct, jestli je to v pořádku. Druhá možnost: bez `id` a `locate` přes `iCalUID`. Falešný Google má kombinaci odmítat `400`. Blokuje K12, protože jde o změnu chování zápisu.

**Rozhodnutí (PR #86):** vytvoření posílá jen `id`. `uid` entity zůstává hodnota klienta, uložená v soukromé vlastnosti `extendedProperties.private["musubi.uid"]`, kterou kodek čte před `iCalUID`. Skutečné `iCalUID` u Googlu (pozvánky, export ICS, kopie účastníků) je `<id>@google.com`.

### 8.2 Pořadí složek jména se u kodeků liší — **střední**

Kontakt s `name.components` v pořadí `given`, `surname` (přirozené pořadí JSContact) vytvoří People, ale CardDAV ho odmítne: `failed unsupported`, „the patched body does not decode to the patched card“ (`musubi-ical/src/vcard/write.rs`; `N` se dekóduje od příjmení, `vcard.rs`). Pořadí `surname`, `given` projde na CardDAV, ale People ho odmítne: „the body does not decode to the patched item“ (`musubi-google/src/encode.rs`; People dekóduje od křestního, `people.rs`). Jedno tělo tedy nejde zapsat k oběma poskytovatelům. **Úkol:** porovnání po zakódování nemá záviset na pořadí složek, které formát neumí uložit (nebo kodek pořadí normalizuje při `project`). Plus test se strukturovaným jménem v obou pořadích proti oběma kodekům.

### 8.3 Konflikt v pořádku, cesta neověřená — **nízká**

Viz 4: výsledek je správný, ale nevíme, jestli doručení dostalo `412` / `400 FAILED_PRECONDITION`, nebo jestli dotaz po startu byl dřív. **Úkol:** při příští živé kontrole držet dotazování (nebo logovat výsledek `apply` na úrovni `debug`), aby se cesta „`Conflict` z `apply`“ ověřila živě.

### 8.4 Stav mutace `sent` chybí v OpenAPI — **nízká**

`GET /v1/mutations/{id}` vrací `state: "sent"` (i v `deliveries[].state`), `openapi.yaml` (`Delivery`) ho nezná. **Úkol:** doplnit do schématu a do popisu `wait`, nebo stav zvenku mapovat na `pending`.

### 8.5 Zavádějící `422` u vytvoření události bez `uid` — **nízká**

Vytvoření události bez `uid` odpoví `422 unsupported_field` se všemi poli (`duration, start, timeZone, title`) místo hlášení, že chybí `uid`. **Úkol:** chybu přesně pojmenovat, nebo `uid` doplnit.

### 8.6 Odmítnutý push se po restartu zkouší znovu — **nízká**

Kalendář svátků odmítá push (`400 pushNotSupportedForRequestedResource`) a engine ho má zkusit znovu za 24 h. Každý restart (9 během K11) ho ale zkusil hned znovu, takže odklad žije jen v paměti. Neškodí, jen 1 požadavek navíc na restart.

## 9. Živě neověřeno

- RSVP a změna času organizátorem: vynecháno, čeká na K8 (druhý účet).
- Vytvoření události Googlu přes syncd, a tím i nejisté vytvoření události Googlu (8.1).
- Cesta `Conflict` přímo z `apply` (8.3).
- Nejisté **smazání** a nejistá **úprava** (zkoušelo se jen vytvoření); `uncertain` s kandidáty a `POST /v1/mutations/{id}/resolve`.
- `429`/`503`/`Retry-After` při zápisu (nenastaly).
- Latence bez pacingu 1 req/s u Googlu (výchozích 600/min).
- Opakující se události, výjimky a `EXDATE` přes syncd (T14 je ověřila jen kodekem), skupiny kontaktů.

## 10. Dopad

Zápisová cesta (přijetí, promítnutí, doručení, konflikt, `locate` po ztracené odpovědi i po pádu) funguje živě u Tasks, People, CalDAV i CardDAV. Kopie ani ztracený zápis nevznikly. Před K12 je nutné opravit 8.1 (vytvoření události Googlu) a rozhodnout 8.2 (pořadí jména). Z2 je živě nad cílem; plán 12.2 má poznámku „neověřeno, jaká odezva je realistická“ nahradit čísly z kapitoly 6.
