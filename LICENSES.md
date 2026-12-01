# Third-party licenses

Bird is MIT. Dependencies are used under their MIT option unless noted.

| Crate | License used |
|---|---|
| libc | MIT option of MIT OR Apache-2.0 |
| serde, serde_core, serde_derive | MIT option of MIT OR Apache-2.0 |
| serde_json | MIT option of MIT OR Apache-2.0 |
| itoa | MIT option of MIT OR Apache-2.0 |
| memchr | MIT option of Unlicense OR MIT |
| zmij | MIT (float formatting pulled in by serde_json) |
| syn, quote, proc-macro2 | MIT option of MIT OR Apache-2.0 |
| unicode-ident | MIT option of (MIT OR Apache-2.0) AND Unicode-3.0 |

`unicode-ident` is a transitive dependency of `serde_derive`. Its character tables are under Unicode-3.0:

```
Copyright (c) 1991-2022 Unicode, Inc. All rights reserved.
Distributed under the Terms of Use in https://www.unicode.org/copyright.html.

Permission is hereby granted, free of charge, to any person obtaining
a copy of the Unicode data files and any associated documentation
(the "Data Files") or Unicode software and any associated documentation
(the "Software") to deal in the Data Files or Software
without restriction, including without limitation the rights to use,
copy, modify, merge, publish, distribute, and/or sell copies of
the Data Files or Software, and to permit persons to whom the Data Files
or Software are furnished to do so, provided that either
(a) this copyright and permission notice appear with all copies
of the Data Files or Software, or
(b) this copyright and permission notice appear in associated
Documentation.

THE DATA FILES AND SOFTWARE ARE PROVIDED "AS IS", WITHOUT WARRANTY OF
ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT OF THIRD PARTY RIGHTS.
IN NO EVENT SHALL THE COPYRIGHT HOLDER OR HOLDERS INCLUDED IN THIS
NOTICE BE LIABLE FOR ANY CLAIM, OR ANY SPECIAL INDIRECT OR CONSEQUENTIAL
DAMAGES, OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE,
DATA OR PROFITS, WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER
TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR
PERFORMANCE OF THE DATA FILES OR SOFTWARE.
```
