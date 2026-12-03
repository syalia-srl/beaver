---
number: 101
title: "3.0: database facade, admin protocols and security helper compatibility"
state: open
labels: []
---

The 3.0 wheel lacks the database-wide field-index report and queue-style
pubsub accessor. Consumers with Pydantic models need the released PBKDF2
`Secret` JSON format. C12 also identifies three incomplete wheel exports.

Verify declarations, transaction rollback, channel delivery, and round trips
against installed 2.5.0. Keep native storage in Rust. Manager lifecycle and
raw SQL are tracked in #98 and #100.
