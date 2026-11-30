# Fáze 3: živá kontrola zápisů Googlu (T13)

Stav: hotovo · datum: 2026-11-29 · plán: [T13](../../plan/phase3.md#t13-živá-kontrola-zápisů-googlu-spouští-koordinátor) · fixtures: [`crates/musubi-google/tests/fixtures/live/t13/`](../../../crates/musubi-google/tests/fixtures/live/t13/)

## 1. Otázka

Platí předpoklady K5? Calendar: `insert` s klientským id z base32hex a `409` při opakování, `patch` a `delete` s aktuálním a zastaralým `If-Match`. Tasks: vynucuje `patch`/`delete` etag v `If-Match`, jaký je tvar odpovědi na `patch`? People: `createContact` s `clientData`, `updateContact` se zastaralým etagem (`400 failedPrecondition` podle O8), zpoždění nového kontaktu ve výpisu s `clientData`, `deleteContact`. Tvar `403` při zápisu bez zápisového scope.

## 2. Metoda a omezení

- 2026-11-29, stávající testovací účet Google. Nový obnovovací token ze souhlasu vlastníka (`consent.py`, PKCE, adresa vložená ručně; starý token z T10 propadl, `invalid_grant`). Udělené scope: `openid`, `userinfo.email`, `calendar.app.created`, `calendar.readonly`, `tasks`, `tasks.readonly`, `contacts`, `contacts.readonly`. `calendar.app.created` dovoluje zápis jen do kalendářů, které aplikace sama založí.
- Skript v Pythonu (jen stdlib) mimo repozitář (`/tmp/t1314/t13.py`). Zapisoval jen do kalendáře, seznamu úkolů a kontaktů s předponou `musubi-t13-`, jejichž id si uložil do stavového souboru před dalším požadavkem. Události bez účastníků, `sendUpdates=none`.
- 68 požadavků (21:28:39–21:30:03 SEČ), nejvýš 1 za sekundu na API. Žádný `429` ani `503`, žádný `Retry-After`; chování Googlu při omezení zápisu zůstává neověřené.
- Fixtures: adresa účtu → `owner@example.com`, tokeny se do nich nedostaly. Id kalendáře, události, úkolu a kontaktu patří smazaným testovacím objektům. Každý soubor nese `status`, `headers`, `body`, u zápisů i `request`. `summary.json` shrnuje všechny výsledky.

## 3. Calendar

Vlastní kalendář `musubi-t13-<hex>` (`calendars.insert` `200`), v něm událost s id `musubit13…` (base32hex).

| požadavek | odpověď |
| --- | --- |
| `events.insert` s klientským `id` | `200`, celá událost, `status: confirmed`, id beze změny |
| `events.insert` se stejným `id` znovu | **`409`**, `reason: duplicate`, „The requested identifier already exists.“ |
| `events.patch` s `If-Match: <aktuální>` | `200`, celá událost, nový etag |
| `events.patch` s `If-Match: <zastaralý>` | **`412`**, `reason: failedPrecondition`, `status: FAILED_PRECONDITION` |
| `events.delete` s `If-Match: <zastaralý>` | **`412`**, `reason: conditionNotMet`, `location: If-Match`, bez `status`; `get` → `200`, `status: confirmed` |
| `events.delete` s `If-Match: <aktuální>` | `204` |
| `events.get` po smazání | **`200`, `status: cancelled`**, nový etag, ostatní pole zůstala (`summary` atd.) |
| `events.insert` se stejným `id` po smazání | **`409`** `duplicate` |

- **`If-Match` u `patch` i `delete` funguje.** Obě `412` mají jiné tělo (`failedPrecondition` × `conditionNotMet`, jen jedno má `status`); rozhoduje jen kód `412`.
- **Smazaná událost zůstává jako náhrobek.** `get` vrací `200` se `status: cancelled`, ne `404`, a id zůstává obsazené: nový `insert` se stejným id dostane `409`.

## 4. Tasks

| požadavek | odpověď |
| --- | --- |
| `tasks.insert` | `200`, celý úkol |
| `tasks.patch` s `If-Match: <aktuální>` | `200`, **celý úkol** (`etag`, `id`, `kind`, `links`, `position`, `selfLink`, `status`, `title`, `updated`, `webViewLink`), nový etag |
| `tasks.patch` s `If-Match: <zastaralý>` | **`412`** `failedPrecondition`, `status: FAILED_PRECONDITION`; název zůstal `v2` |
| `tasks.delete` s `If-Match: <zastaralý>` | **`412`** `conditionNotMet`; `get` → `200`, úkol existuje |
| `tasks.delete` s `If-Match: <aktuální>` | `204` |

**Tasks etag vynucuje** u `patch` i `delete`, se stejnými těly `412` jako Calendar. `patch` bez `If-Match` se nezkoušel.

## 5. People

| požadavek | odpověď |
| --- | --- |
| `createContact` s `clientData` (`key: musubi`) | `200`, celá osoba, `clientData` vrácené s `metadata.source` |
| `updateContact` s aktuálním `etag` | `200`, nový etag, změna uložena |
| `updateContact` se zastaralým `etag` | **`400`**, `status: FAILED_PRECONDITION`, „Request person.etag is different than the current person.etag…“, **bez `errors[]`** |
| `updateContact` bez `etag` | **`400`**, `status: INVALID_ARGUMENT`, „Request must set person.etag…“ |
| `deleteContact` | `200`, tělo `{}` |
| `deleteContact` znovu (neexistuje) | **`404`**, `status: NOT_FOUND` |

- **Konflikt v People je `400`, ne `412`** (potvrzuje O8). Od chybějícího etagu ho odliší jen `error.status`: `FAILED_PRECONDITION` × `INVALID_ARGUMENT`. Text zprávy ani `reason` k tomu potřeba nejsou (`reason` People nevrací).
- **Zpoždění ve výpisu:** 5 vzorků, každý nový kontakt s vlastní hodnotou `clientData`; `people/me/connections?personFields=clientData&sortOrder=LAST_MODIFIED_DESCENDING` ho našel **hned při prvním dotazu** (0,1 s po `createContact`) i s `clientData`, 5 z 5. „Několik minut“ z O8 se nepotvrdilo. Výpis přes `syncToken` se v T13 neměřil (T10: 0,1–0,2 s v deltě).

## 6. `403` bez zápisového scope

Token zúžený obnovou na `calendar.readonly`, `tasks.readonly` a `contacts.readonly`:

| API | odpověď |
| --- | --- |
| Calendar `calendars.insert` | `403 PERMISSION_DENIED`, `errors[].reason: insufficientPermissions` a `ErrorInfo.reason: ACCESS_TOKEN_SCOPE_INSUFFICIENT` |
| Tasks `tasklists.insert` | totéž |
| People `createContact` | `403 PERMISSION_DENIED`, jen `ErrorInfo.reason: ACCESS_TOKEN_SCOPE_INSUFFICIENT` |

Stejné tvary jako při čtení v T10; dnešní `is_missing_scope` v `musubi-google` je pozná.

## 7. Úklid

Kontakty (5 ze vzorků zpoždění, testovací kontakt už byl smazaný) a seznam úkolů se smazaly a ověřily `404`. **Kalendář:** `calendars.delete` vrátil `204`, ale `GET` hned potom ještě `200`; skript proto hlásil kalendář jako zbylý. Opakovaný úklid o 26 s později dostal na `GET` `404` (a ověření znovu `404`). Smazání kalendáře se tedy propisuje se zpožděním (eventual consistency), ve stavu nezůstalo nic.

## 8. Hodnoty do K5

| druh | `conditional_update` | `conditional_delete` | `client_id` | zdroj |
| --- | --- | --- | --- | --- |
| Calendar (událost) | `StrongValidator` (`If-Match`, `412`) | `StrongValidator` (`If-Match`, `412`) | base32hex, 5–1024 znaků; id je jednorázové (3) | 3 |
| Tasks | `StrongValidator` (`If-Match`, `412`) | `StrongValidator` (`If-Match`, `412`) | `None` (server klientské `id` ignoruje, T10) | 4 |
| People | `StrongValidator` (etag v těle, `400 FAILED_PRECONDITION`) | `None` (`deleteContact` etag nepřijímá) | `None` (dohledání přes značku v `clientData`) | 5 |

## 9. Dopad na K5

- **Mapování chyb.** `412` z Calendar i Tasks → `Conflict` podle kódu, bez ohledu na tělo. People: `400` s `error.status == "FAILED_PRECONDITION"` → `Conflict`; jiné `400` (`INVALID_ARGUMENT`, chybějící etag) → `Rejected`. Rozhoduje strojové pole `error.status`, ne text zprávy. Falešný Google má mít chybu `PreconditionFailed400` přesně v tvaru z `people.updateContact.stale.json` (bez `errors[]`). `403` zápisu → `MissingScope` stávajícím `is_missing_scope` (6).
- **Id události je jednorázové.** Po smazání drží náhrobek id dál a `insert` se stejným id dostane `409`. Opětovné vytvoření téhož umístění po smazání nesmí odvodit stejné id (potřebuje nové, např. s generací v odvození), jinak skončí `KeyTaken`. Obnova náhrobku přes `update` se `status: confirmed` se neověřovala.
- **Náhrobek jako `cancelled`.** `events.get` po smazání vrací `200` se `status: cancelled`. `locate` po nejistém smazání musí `cancelled` brát jako `Absent` (smazání prošlo), ne jako `Found`. `locate` po `409` (`KeyTaken`) při vytvoření: `cancelled` znamená, že id patří smazané události, ne „shoda obsahu“ ani `remote_id_collision`; s jednorázovým id to nastane jen při chybě v odvození.
- **People `NotVisibleYet` bude vzácné.** Nový kontakt i s `clientData` byl ve výpisu hned (0,1 s, 5/5). Opakování `locate` do 10 min z kapitoly 5.3 zůstává jako pojistka pro O8, ale v běžném provozu ho `locate` nepotřebuje.
- **Smazání kalendáře je eventually consistent.** Po `204` může `GET` ještě desítky sekund vracet `200`. Kontrola „smazáno“ hned po vlastním `204` nesmí `200` brát jako neúspěch smazání. Operace s kolekcemi jsou ve fázi 3 mimo rozsah; týká se to testů a úklidu. U událostí se to neprojevilo (`get` hned po `delete` dal `cancelled`).
- **Odpověď na `patch`** (Calendar i Tasks) je celý prostředek s novým etagem: `Applied` ho vezme jako nový základ bez dalšího `get`.
- **Neověřeno:** `429`/`503`/`Retry-After` při zápisu (nenastaly), `patch` Tasks bez `If-Match`, obnova smazané události, zpoždění zápisu People v deltě přes `syncToken`.
- **Otevřené po K5 (revize #74, L6 a L8):** zda Google při vložení úkolu přepisuje `completed` (Tasks `locate` ho porovnává; přepsání by ztracené vytvoření splněného úkolu nenašlo a poslalo znovu), živě neověřeno. People `locate` čte při každém volání celý výpis spojení; omezit ho řazením `LAST_MODIFIED_DESCENDING` a koncem před `sent_at`.
