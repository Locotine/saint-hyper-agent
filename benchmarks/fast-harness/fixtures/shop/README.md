# Shop

The order engine behind a small web shop. Everything is plain JavaScript modules without dependencies.

- `src/shop.js` wires the services together; start reading there.
- `docs/rules.md` holds the business rules. When code and rules disagree, the rules win.
- All amounts are whole cents. All rates are basis points: 100 is one percent.

Run every test with `node --test`. `test/gateway.test.js` waits for real retries and takes about ten seconds; run a single file with `node --test test/money.test.js`.
