# Fáze 3: živá kontrola zápisů Googlu (T13)

Stav: **neproběhla, čeká na souhlas vlastníka** · datum: 2026-11-29 · plán: [T13](../../plan/phase3.md#t13-živá-kontrola-zápisů-googlu-spouští-koordinátor)

## 1. Otázka

Platí předpoklady K5? Calendar: `insert` s klientským id z base32hex a `409` při opakování, `patch` a `delete` s aktuálním a zastaralým `If-Match`. Tasks: vynucuje `patch`/`delete` etag v `If-Match`, jaký je tvar odpovědi na `patch`? People: `createContact` s `clientData`, `updateContact` se zastaralým etagem (`400 failedPrecondition` podle O8), zpoždění nového kontaktu ve výpisu s `clientData`, `deleteContact`. Tvar `403` při zápisu bez zápisového scope.

## 2. Proč neproběhla

- **Žádný uložený token Googlu nefunguje.** Obnovovací token z T10 (`t10.json`, scope `contacts`, `tasks`, `userinfo.email`, `openid`) vrací při obnově `400 invalid_grant` („Token has been expired or revoked“), i se zúženým `scope`. Token vznikl 16. 11.; projekt GCP je zřejmě v režimu „Testing“, kde obnovovací token platí 7 dní. Klient (`k10.json`) je ten správný: chyba by jinak byla `unauthorized_client`.
- **Token se scope pro kalendář neexistuje.** `t10.json` kalendář nemá, `k8.json`, `k8.env` a `k10.json` nesou jen údaje klienta OAuth, žádný token. Tokeny účtů v datových adresářích instancí K8 a K10 (šifrované) se neotevíraly: vznikly 12. a 22. 11., platnost v režimu „Testing“ by jim také vypršela, a scope `calendar.events` neumožňuje založit vlastní kalendář, do kterého jediného smí T13 zapisovat.
- **Souhlas přes loopback nejde.** Klient OAuth má registrovanou jen adresu `…/v1/oauth/google/callback` z `public_url` instance `musubi-syncd`. `http://127.0.0.1:<port>/` i `http://localhost…` Google odmítne s `redirect_uri_mismatch` (ověřeno požadavkem na autorizační adresu bez přihlášení). Adresa `public_url` teď nikam nevede (Tailscale ji neobsluhuje), takže skript souhlasu přijímá kód vložením adresy, na které prohlížeč skončí.

## 3. Připravený postup

Skripty jsou mimo repozitář v `/tmp/t1314/` (`lib.py`, `consent.py`, `t13.py`); tajemství čtou ze souborů v `~/.config/musubi-sync/`, nikdy z argumentů.

1. Vlastník spustí v terminálu `python3 -I /tmp/t1314/consent.py`, otevře vypsanou adresu v prohlížeči přihlášeném k testovacímu účtu, odsouhlasí a vloží adresu, na které prohlížeč skončí (chybová stránka nevadí). Skript ověří `state` a PKCE a uloží obnovovací token do `~/.config/musubi-sync/t13.json` (0600). Scope: `openid`, `userinfo.email`, **`calendar.app.created`** (vlastní kalendáře a události jen v nich, jiné kalendáře token změnit nemůže), `calendar.readonly`, `tasks`, `tasks.readonly`, `contacts`, `contacts.readonly`. Čtecí scope slouží jen k zúžení tokenu pro kontrolu `403`.
2. Koordinátor spustí `python3 -I /tmp/t1314/t13.py` (běží do ~20 min kvůli vzorkování zpoždění People). Skript zapisuje jen do kalendáře, seznamu úkolů a kontaktů s předponou `musubi-t13-`, jejichž id si ukládá do stavového souboru, a na konci je smaže a ověří `404`. Samostatně: `python3 -I /tmp/t1314/t13.py cleanup`.
3. Kroky skriptu:
   - Calendar: `calendars.insert`; `events.insert` s id z base32hex (`sendUpdates=none`, bez účastníků); stejný `insert` znovu; `patch` s aktuálním a zastaralým `If-Match`; `delete` se zastaralým `If-Match` a `get` po něm; `delete` s aktuálním; `get` smazané; `insert` se stejným id po smazání.
   - Tasks: `tasklists.insert`; `tasks.insert`; `patch` s aktuálním a zastaralým `If-Match` (a zda se zastaralá změna uložila); `delete` se zastaralým `If-Match` a `get` po něm; tvar odpovědi `patch`.
   - People: `createContact` s `clientData`; `updateContact` s aktuálním, zastaralým a bez etagu; 5 vzorků zpoždění nového kontaktu s `clientData` ve výpisu `connections` (dotaz každou ~1 s, nejvýš 5 min na vzorek a 15 min celkem); `deleteContact` a opakovaný `deleteContact`.
   - `403`: token zúžený na `tasks.readonly`, `contacts.readonly` a `calendar.readonly` zkusí zápis do každého API.
   - Nejvýš 1 požadavek za sekundu na API, ústup při `429`/`503` podle `Retry-After`. Fixtures bez osobních dat (adresa účtu → `owner@example.com`, tokeny `REDACTED`).

## 4. Otevřené otázky

Všechny zůstávají **(neověřeno)**: vynucení etagu v Tasks (`patch`, `delete`), `clientData` a zpoždění ve výpisu People, tvar chyby People se zastaralým etagem, `409` na opakovaný `insert` v Calendar, `delete` se zastaralým `If-Match` v Calendar, tvar `403` při zápisu bez zápisového scope.

## 5. Hodnoty do K5 (předběžné)

Dokud T13 neproběhne, platí jen hodnoty z dokumentace a z T10. K5 se podle plánu bez T13 nepřijme.

| druh | `conditional_update` | `conditional_delete` | `client_id` | zdroj |
| --- | --- | --- | --- | --- |
| Calendar (událost) | `Unproven` | `Unproven` | base32hex, 5–1024 znaků | dokumentace API, plán fáze 1 |
| Tasks | `Unproven` | `Unproven` | `None` (server klientské `id` ignoruje) | T10 |
| People | `Unproven` (O8 dokumentuje `400 failedPrecondition`) | `None` (`deleteContact` etag nepřijímá) | `None` (dohledání přes značku v `clientData`) | dokumentace API, O8 |

## 6. Dopad

- T13 a s ní přijetí K5 čekají na krok 1 vlastníka. Obnovovací token z něj bude v režimu „Testing“ platit 7 dní; T13 je potřeba spustit do té doby.
- Pro provoz: v režimu „Testing“ propadne obnovovací token každého připojeného účtu Google za 7 dní (`invalid_grant`). Účet pak musí přejít do stavu `missing`, ne opakovat obnovu.
