# Business rules

## Prices

1. A line costs its unit price times its quantity.
2. Discounts apply to the sum of the lines, before tax and shipping. Only the best single discount counts; discounts never add up.
3. A discount never takes more than the sum of the lines.
4. Tax is charged on the discounted sum, by the rate of each product's tax class. The discount is spread over the lines in proportion to what they cost.
5. Shipping is taxed at the standard rate of the destination.

## Shipping

1. The price depends on the zone and on the total weight; every started kilogram counts.
2. Orders whose discounted sum reaches the free-shipping limit of the zone ship for free.
3. Express doubles the price and is never free: a free order pays the normal price once.

## Stock

1. Placing an order reserves its stock. Shipping commits it, cancelling releases it.
2. An order that cannot be reserved completely reserves nothing.

## Payment

1. A declined card is final. A network error is tried again, up to the configured number of attempts, and the wait doubles each time.
2. A refund never exceeds what was paid and not refunded yet.

## Loyalty

1. A customer earns one point per full euro of the discounted sum when the order ships.
2. Tiers depend on the points earned in total, not on the points left.
3. A full refund takes the points of that order back.
