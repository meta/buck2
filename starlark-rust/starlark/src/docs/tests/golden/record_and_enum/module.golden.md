# @generated
# To regenerate, run:
# ```
# STARLARK_RUST_REGENERATE_GOLDEN_TESTS=1 cargo test -p starlark --lib
# ```

# module

A module that makes a record type and an enum type.

## Color

```python
Color: enum[Color]
```

---

## IpAddress

```python
IpAddress: record[IpAddress]
```

---

## connect

```python
def connect(to: IpAddress, color: Color) -> None
```
