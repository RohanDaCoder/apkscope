# apkscope il2cpp dump schema

`apkscope il2cpp <input> --dump --json` emits one JSON document describing a Unity
IL2CPP game. This is its contract. The same document is the `--diff` input, the
parsed-dump cache format and the MCP `il2cpp` tool's dump payload.

- name: `apkscope.il2cpp.dump`
- version: `1` (bump on breaking changes; new fields may appear within a version)
- the diff tool emits `apkscope.il2cpp.diff` version `1`

## Top-level fields

| field | type | always | meaning |
| --- | --- | --- | --- |
| `schema` | `{name, version}` | yes | self-description |
| `metadata_version` | number | yes | the metadata file's own version int (24 for all v24.x) |
| `metadata_version_detail` | string | yes | the family actually parsed: `24.0`, `24.1`, `24.2`, `24.4`, `27`, `29`, `31`, `38`… |
| `unity` | string | yes | engine version: from `libil2cpp.so`'s version string, else `"?"` |
| `unity_estimated` | bool | yes | true when `unity` is a range guessed from `metadata_version_detail` |
| `arch` | string | yes | `arm64-v8a` or `armeabi-v7a` |
| `abi` | string, null | yes | the split's ABI directory (null for raw `--so` input) |
| `flat_dump` | bool | yes | true when the lib was a memory dump (addresses are file offsets) |
| `protected` | string, null | yes | what protection was detected and handled (or reported unreadable) |
| `failures` | [string] | yes | what the dump could not get, with reasons (registration missing, types table missing, unreadable classes) |
| `salvage` | [string] | yes | repairs a runtime patch or corruption forced (clamped sections) |
| `sections` | [section] | yes | every metadata table the dump reads, with a state |
| `registrations` | object | yes | addresses found in the binary (each field null when not found) |
| `classes` | [class] | yes | one entry per readable type definition |
| `methods` | [method] | yes | every method whose address resolved |
| `literals` | [string] | yes | the string-literal table, XOR-decoded when detected |

## section

`{name, offset, size, count, state}` — `state` is `ok` or `clamped` (the header claimed
more than the file holds; the parse continued with the clamped size).

## registrations

`{metadata, code_gen_modules, types}` — hex string addresses (base-relative for a flat
dump) or null. Display-only in a cached document: a re-read needs the binary.

## class

| field | type | always | meaning |
| --- | --- | --- | --- |
| `image` | string | yes | the assembly (`Assembly-CSharp.dll`) |
| `name` | string | yes | `Namespace.Class` |
| `type_def_index` | number | yes | index into the metadata's typedef table |
| `token` | number | yes | the typedef's metadata token |
| `valuetype` | bool | yes | struct (or enum) |
| `enum_type` | string, null | yes | an enum's underlying primitive type |
| `parent` | string, null | yes | resolved parent class name |
| `size` | number, null | yes | instance size: the binary's sizes table, else computed |
| `size_computed` | bool | yes | true when `size` is a computed estimate |
| `offsets` | string | yes | `binary` (field-offset tables), `computed` (an estimate) or `` (none) |
| `obfuscated` | string, null | yes | why the member names look machine-renamed (a heuristic lead, not a verdict) |
| `fields` | [field] | yes | |

## field

`{name, type, offset, token, static, const}` — `type` is a readable name when the types
table was found, else `type#N`; `offset` is the instance offset, null when unknown
(statics and consts have no instance storage); `static`/`const` come from the field's
`Il2CppType` attrs plus the negative-entry convention in the binary table.

## method

`{method, image, addr, thumb, empty, shared_bodies}` — `addr` is hex, the Thumb bit
cleared (`thumb` marks those); `empty` is an immediate-return body; `shared_bodies`
counts the other methods folded into the same address by the linker.

## Versioning

`version` stays `1` while fields are only added. Consumers must ignore unknown fields.
