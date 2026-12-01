# Kotak fee research — 8 October 2026

Historical public estimates, **not an activated account fee profile**. Current
model-led simulation costs are in [strategy](../STRATEGY.md#fees).

| Component, ordinary NSE non-delivery cash | Dated public estimate |
| --- | --- |
| Exchange transaction / IPFT | ₹306.99 / ₹0.01 per crore, each side |
| SEBI non-debt fee | ₹10/crore, each side |
| Qualifying non-delivery STT | 0.025%, sell |
| Stamp, non-debenture securities | 0.003%, buy |
| GST | 18% of applicable service-charge base |

[NSE/FA/73061](https://nsearchives.nseindia.com/content/circulars/FA73061.pdf)
changed the transaction/IPFT split effective March 2026;
[NSE's levy table](https://www.nseindia.com/static/invest/first-time-investor-sebi-turnover-fees-stt-other-levies)
defines classifications. [Kotak's calculator](https://www.kotakneo.com/calculator/brokerage-calculator/)
is indicative. Public API brokerage waivers do not remove taxes or certify this
account's plan, delivery/ETF classification, exceptions or invoice aggregation.

[STT rule 4](https://www.sebi.gov.in/sebi_data/attachdocs/apr-2017/1492087548939.pdf)
provides nearest-rupee rounding with half upward. The book models that rule
per order (`stt_rounding: "nearest_rupee"`), separately from the optional
aggregate **upward** `rounding_increment` on the whole order charge. A real
contract note aggregates a session's trades per scrip, so a per-order charge
can differ from the note by up to ₹0.50. Per-fill simulation charges do not
establish broker partial-fill/invoice rounding.
`CostStack::cash_requirement` and affordable-lot sizing include configured
costs/slippage; zero brokerage advertising never authorises zero aggregate
costs.

## The modelled cash stack

`paper_costs` names the statutory parts in bps (see
[paper costs](../../packaging/rust/CONFIGURATION.md#paper-costs)):

| Component | Shipped cash value | Source and caveat |
| --- | --- | --- |
| Brokerage | ₹0.01 per order, 0 bps | Simulated; no account plan is certified |
| Exchange transaction + IPFT | 0.307 bps, each side | ₹306.99 + ₹0.01 per crore, dated public estimate above |
| SEBI fee | 0.01 bps, each side | ₹10 per crore |
| STT, delivery equity | 10 bps on the purchase and the sale | 0.1% each side; the audit's floor |
| STT, intraday equity | 2.5 bps on the sale | 0.025% non-delivery sale |
| STT, delivery ETF | 0 on the purchase, 0.1 bps on the sale | 0.001% sale of fund units; the NSE levy table is undated, so this rate is an assumption |
| STT, intraday ETF | 2.5 bps on the sale | Non-delivery fund sale; unverified against a dated circular |
| Stamp duty | 0.3 bps on the purchase | 0.003% of consideration |
| GST | 1800 bps of brokerage, exchange and SEBI | 18% |
| DP charge | ₹15.93 per delivered sale order | ₹13.50 plus 18% GST, a mid-range CDSL/NSDL figure; the account's own invoice is the certificate |

Broker DP charges differ per broker and per scrip per day. The model charges
one DP amount per delivered sale order, so several delivered sales of one
scrip in a day overstate the charge.

A buy is charged the delivery STT because the book cannot know the holding
period at the fill. A sale closing units bought in the same session pays the
intraday rate; a sale of units held from an earlier session pays the delivery
rate. A same-session round trip therefore pays the buy's delivery STT and the
sale's intraday STT, which overstates a true intraday round trip by the
delivery buy rate and never understates it.

Account-specific certification is not established. Preserve fee-version/run
bindings, original receipts and charges. Future evidence work is tracked in
[GitHub Issues](https://github.com/TharunChougoni/nivra/issues); this reference
grants no live authority.
