"""Document collections with full-text and fuzzy search on the native engine."""

from __future__ import annotations

import json
import uuid
from typing import IO, TYPE_CHECKING, Any, Generic, Literal, TypeVar

from pydantic import BaseModel

from .queries import Filter

if TYPE_CHECKING:
    from . import AsyncBeaverDB

T = TypeVar("T")
from .events import _EventsMixin
from .lifecycle import _locked_mutation, _mutation_lock


class Document(BaseModel, Generic[T]):
    id: str
    body: T


class ScoredDocument(BaseModel, Generic[T]):
    document: Document[T]
    score: float | None = None


def _validate_format(format):
    if format not in ("json", "jsonl"):
        raise ValueError("format must be 'json' or 'jsonl'")


def _validate_strategy(strategy):
    if strategy not in ("overwrite", "append"):
        raise ValueError("strategy must be 'overwrite' or 'append'")


def _serialize(body):
    if isinstance(body, BaseModel):
        return body.model_dump_json()
    return json.dumps(body)


class DocumentQuery(Generic[T]):
    """A fluent query builder: full text, fuzzy, filters, sort and paging."""

    def __init__(self, manager: AsyncBeaverDocuments[T]):
        self._manager = manager
        self._search_query: str | None = None
        self._search_fields: list[str] | None = None
        self._fuzzy_query: str | None = None
        self._filters: list[Filter] = []
        self._sort_fields: list[tuple[str, str]] = []
        self._limit: int | None = None
        self._offset: int | None = None

    def fts(self, query: str, on: list[str] | None = None) -> DocumentQuery[T]:
        self._search_query = query
        self._search_fields = on
        return self

    def fuzzy(self, query: str) -> DocumentQuery[T]:
        self._fuzzy_query = query
        return self

    def where(self, *expressions) -> DocumentQuery[T]:
        for expression in expressions:
            if not isinstance(expression, Filter):
                raise TypeError(
                    f"Expression {expression} is invalid. "
                    "Use `query(Model)` to create valid filters."
                )
        self._filters.extend(expressions)
        return self

    def sort(self, **kwargs: Literal["ASC", "DESC"]) -> DocumentQuery[T]:
        self._sort_fields.extend(kwargs.items())
        return self

    def limit(self, limit: int) -> DocumentQuery[T]:
        self._limit = limit
        return self

    def offset(self, offset: int) -> DocumentQuery[T]:
        self._offset = offset
        return self

    async def execute(self) -> list[ScoredDocument[T]]:
        return await self._manager._execute_query(self)

    def __await__(self):
        return self.execute().__await__()

    async def __aiter__(self):
        for document in await self.execute():
            yield document


class AsyncDocumentsBatch(Generic[T]):
    """Buffer documents and apply them in one transaction on exit."""

    def __init__(self, manager: AsyncBeaverDocuments[T]):
        self._manager = manager
        self._pending: list[tuple[Document[T], bool, bool]] = []

    def index(
        self,
        document: Document[T] | None = None,
        id: str | None = None,
        body: T | None = None,
        fts: bool = True,
        fuzzy: bool = False,
    ) -> Document[T]:
        doc = self._manager._normalize_doc(document, id, body)
        self._pending.append((doc, fts, fuzzy))
        return doc

    async def __aenter__(self) -> AsyncDocumentsBatch[T]:
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb) -> None:
        if exc_type is not None or not self._pending:
            return
        pending, self._pending = self._pending, []
        async with _mutation_lock(self._manager):
            await self._manager._handle().index_many_raw(
                [
                    (doc.id, _serialize(doc.body), fts, fuzzy)
                    for doc, fts, fuzzy in pending
                ]
            )


class AsyncBeaverDocuments(Generic[T], _EventsMixin):
    """JSON documents with field-aware full-text search and fuzzy search."""

    def __init__(self, name: str, db: AsyncBeaverDB, model: type[T] | None = None):
        if not isinstance(name, str):
            raise TypeError("name must be a string")
        if not name:
            raise ValueError("document collection name must be nonempty")
        self._name = name
        self._db = db
        self._model = model
        self._doc_model = Document[model] if model else Document[Any]
        self._init_lifecycle()

    def _handle(self):
        import asyncio

        native = self._db._connected()
        scope = self._db._scopes.get(asyncio.current_task())
        return (native if scope is None else scope.tx).docs(self._name)

    def _document(self, id: str, body: Any) -> Document[T]:
        return self._doc_model(id=id, body=body)

    def _normalize_doc(self, document, id, body) -> Document[T]:
        if document is not None:
            if not isinstance(document, Document):
                return self._document(id or uuid.uuid4().hex, document)
            return document
        if body is not None:
            return self._document(id or uuid.uuid4().hex, body)
        raise ValueError("Must provide either 'document' or 'body'.")

    @_locked_mutation
    async def index(
        self,
        document: Document[T] | None = None,
        id: str | None = None,
        body: T | None = None,
        fts: bool = True,
        fuzzy: bool = False,
    ) -> Document[T]:
        """Insert or replace a document and rebuild its index rows."""
        doc = self._normalize_doc(document, id, body)
        await self._handle().index_raw(doc.id, _serialize(doc.body), fts, fuzzy)
        return doc

    async def get(self, id: str) -> Document[T]:
        """Return one document. Raises KeyError if it is missing."""
        id, text = await self._handle().get_raw(id)
        return self._document(id, json.loads(text))

    async def get_many(self, ids: list[str]) -> list[Document[T]]:
        """Return the documents that exist, in id order."""
        rows = await self._handle().get_many_raw(list(ids))
        return [self._document(id, json.loads(text)) for id, text in rows]

    @_locked_mutation
    async def drop(self, id_or_document: str | Document[T]):
        """Remove a document and both of its index entries."""
        id = (
            id_or_document.id
            if isinstance(id_or_document, Document)
            else id_or_document
        )
        # 2.5's automatic payload was `str(id_or_document)`, so a Document
        # keeps its repr and a plain id is the text itself.
        await self._handle().drop(id, str(id_or_document))

    def query(self) -> DocumentQuery[T]:
        return DocumentQuery(self)

    async def search(
        self,
        query: str | None = None,
        on: list[str] | None = None,
        fuzzy: bool = False,
        *,
        where: list | None = None,
        sort: dict | None = None,
        limit: int | None = None,
        offset: int | None = None,
    ) -> list[ScoredDocument[T]]:
        builder = self.query()
        if query is not None:
            builder = builder.fuzzy(query) if fuzzy else builder.fts(query, on=on)
        if where:
            builder = builder.where(*where)
        if sort:
            builder = builder.sort(**sort)
        if limit is not None:
            builder = builder.limit(limit)
        if offset is not None:
            builder = builder.offset(offset)
        return await builder.execute()

    async def _execute_query(self, query: DocumentQuery[T]) -> list[ScoredDocument[T]]:
        filters = json.dumps(
            [
                {
                    "path": filter.path,
                    "operator": filter.operator,
                    "value": filter.value,
                }
                for filter in query._filters
            ]
        )
        sort = json.dumps([[field, order] for field, order in query._sort_fields])
        rows = await self._handle().search_raw(
            filters,
            query._search_query,
            list(query._search_fields or []),
            query._fuzzy_query,
            sort,
            query._limit,
            query._offset,
        )
        return [
            ScoredDocument(document=self._document(id, json.loads(text)), score=score)
            for id, text, score in rows
        ]

    async def count(self) -> int:
        return await self._handle().count()

    @_locked_mutation
    async def clear(self):
        await self._handle().clear()

    async def __aiter__(self):
        for row in await self._handle().snapshot_raw():
            yield self._document(row[0], json.loads(row[1]))

    async def dump(
        self,
        fp: IO[str] | None = None,
        format: str = "json",
        indent: int = 2,
    ) -> dict | None:
        """Serialize every document; JSONL needs a file object."""
        _validate_format(format)
        if format == "jsonl" and fp is None:
            raise ValueError("JSONL format requires fp.")
        rows = await self._handle().snapshot_raw()
        items = [{"id": id, "body": json.loads(text)} for id, text in rows]
        if format == "json":
            result = {
                "metadata": {
                    "type": "Documents",
                    "name": self._name,
                    "count": len(items),
                },
                "items": items,
            }
            if fp is None:
                return result
            json.dump(result, fp, indent=indent)
            return None
        for item in items:
            fp.write(json.dumps(item) + "\n")
        return None

    async def load(
        self, fp: IO[str], format: str = "json", strategy: str = "overwrite"
    ) -> None:
        """Load a dump atomically. Every record needs an id and a body."""
        _validate_format(format)
        _validate_strategy(strategy)
        if format == "json":
            document = json.load(fp)
            if not isinstance(document, dict):
                raise ValueError("document dump must be an object")
            records = document.get("items", [])
            if not isinstance(records, list):
                raise ValueError("document dump requires an items array")
        else:
            records = [json.loads(line) for line in fp if line.strip()]
        items = []
        for record in records:
            if not isinstance(record, dict):
                raise ValueError("document entry must be an object")
            if "id" not in record:
                raise ValueError("document entry requires an id")
            if "body" not in record:
                raise ValueError(f"document {record['id']!r} requires a body")
            items.append((record["id"], json.dumps(record["body"])))
        await self._handle().load_raw(strategy, items)

    def batched(self) -> AsyncDocumentsBatch[T]:
        return AsyncDocumentsBatch(self)
