# `api`

The shop's API.

| Item | Summary |
|---|---|
| error [`OutOfStock`](#outofstock) | Not in stock. |
| struct [`Order`](#order) | One order. |
| protocol [`Orders`](#orders) | Orders things. |

<a id="outofstock"></a>

## error `OutOfStock`

Not in stock.

Ordinal `0`. Message: `{item} is out of stock`

| Field | Type |
|---|---|
| `item` | `string` |

<a id="order"></a>

## struct `Order`

One order.

| Field | Type |
|---|---|
| `customer` | [`Customer`](types.md#customer) |
| `payments` | [`Payment`](types.md#payment)`[]` |
| `method` | [`HttpMethod`](https://comlineproject.github.io/docs/reference/package/schema/std/http/#httpmethod) |
| `lines` | union(`u32` `string`) |
| `greeting` | [`Greeting`](deps/localdeps/greeting.md#greeting) (optional) |

<a id="orders"></a>

## protocol `Orders`

Orders things.

<a id="orders-place"></a>

### function `place`

```comline
function place(order: Order) -> u64 ! OutOfStock;
```

Place an order.

| Argument | Type | Description |
|---|---|---|
| `order` | [`Order`](#order) | what to place |

<a id="orders-ping"></a>

### function `ping`

```comline
function ping();
```

<a id="orders-cancel"></a>

### function `cancel`

```comline
function cancel(order: Order) -> bool;
```

Cancel an order.

| Argument | Type |
|---|---|
| `order` | [`Order`](#order) |

**On the wire**

| | | from |
|---|---|---|
| format | `comline.packed@1` | core's default |
| envelope | `comline.call@2` | core's default |
| handshake | `comline.handshake@1` | core's default |

**Guarantees**

| guarantee | | why | accepted |
|---|---|---|---|
| schema agreement | held |  |  |
| wire agreement | held |  |  |
| wire conformance | held |  |  |
| version honesty | held |  |  |
