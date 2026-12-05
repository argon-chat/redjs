# Supplemental WebKit headers

The AOT prebuilt includes its generated builtin table sources but omits these
private headers they include. These are unmodified copies from
`oven-sh/WebKit@21a350edab3cbc4a789d6515e14213a408af6868`:

| Local file | Upstream source | Git blob SHA-1 |
|---|---|---|
| config.h | [Source/JavaScriptCore/config.h](https://github.com/oven-sh/WebKit/blob/21a350edab3cbc4a789d6515e14213a408af6868/Source/JavaScriptCore/config.h) | `27f1675c8544d4d23f5eab80e2db28d7a4b8babb` |
| BuiltinExecutables.h | [Source/JavaScriptCore/builtins/BuiltinExecutables.h](https://github.com/oven-sh/WebKit/blob/21a350edab3cbc4a789d6515e14213a408af6868/Source/JavaScriptCore/builtins/BuiltinExecutables.h) | `78bb986769661f4346ba4e5d4c27c54f7d2cc631` |

Their original copyright and license notices are retained in each file.
The generated table sources themselves are compiled directly from the
hash-verified prebuilt archive; no substitute builtin table is maintained here.
When updating JSC, review these supplemental headers against the new pin as well.
