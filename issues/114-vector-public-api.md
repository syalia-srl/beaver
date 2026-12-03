---
number: 114
title: Restore vector query and returned item parity with Beaver 2.5
state: open
labels: []
---

The 3.0 vector API from the motor audit lacks the 2.5 ID whitelist and does not expose metadata restrictions through the installed wheel and browser. Point reads from those clients return coordinates alone. Search results omit coordinates and compatibility scores.

The installed 2.5.0 probe measures exact and LSH restrictions, combined top-k, missing data and returned fields. The native comparison exercises exact and graph storage tiers, rollback and a released writer in the same process. The accepted cache repair is already in the audit base.
