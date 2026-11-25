// The producer API (docs/producers.md) and the engine's entry points (docs/run-modes.md)
// for a Node.js host. Requests, responses, documents, and records are the JSON those
// documents and docs/query.md specify.

/**
 * What an error's `code` says failed. Every rejection is an `Error` with Quarry's text as
 * its `message` and one of these as its `code`:
 *
 *    * `InvalidArg`: the binding refused an argument, such as a version that is not a
 *      whole number, options that name no store, or a transaction used after its commit.
 *    * `InvalidRequest`: Quarry refused a document, schema, request, setting, or ID.
 *    * `NotFound`: an object Quarry expected does not exist, such as an index with no
 *      epoch yet.
 *    * `CorruptData`: an object's bytes do not decode as its format.
 *    * `Other`: anything else, such as a storage or network failure.
 *
 * An argument of the wrong JavaScript type rejects with a `TypeError` whose `code` is
 * napi's, such as `StringExpected`.
 */
export type QuarryErrorCode = 'InvalidArg' | 'InvalidRequest' | 'NotFound' | 'CorruptData' | 'Other';

export interface QuarryError extends Error {
   code: QuarryErrorCode;
}

/** Give either `durableBucket` (S3) or `dataDirectory` (local), never both. */
export interface QuarryOptions {

   /** S3: the durable (general purpose) bucket. */
   durableBucket?: string;

   /**
    * S3: the serving (S3 Express One Zone directory) bucket. Omit to serve from the
    * durable bucket.
    */
   servingBucket?: string;

   /**
    * Local stores instead of S3: a data directory, as the command-line tool's `--data`.
    * For tests and local runs.
    */
   dataDirectory?: string;

   /** The memory cache's size in MiB (the Lambda hosts' `CACHE_MB`). */
   cacheMb?: number;

   /**
    * Disk cache for the serving tier's small reads: a folder, for example under `/tmp`,
    * and its size in MiB (the Lambda query host's `DISK_CACHE_MB`). Give both or neither.
    * `open` deletes everything in the folder, so give it a folder of its own.
    */
   diskCacheDirectory?: string;
   diskCacheMb?: number;

   /** Connections to the serving bucket (the Lambda hosts' `MAX_SOCKETS`); 64 when omitted. */
   maxSockets?: number;

   /** Compress the parts a transaction writes with gzip, for a slow link to storage. */
   compressParts?: boolean;
}

export interface ReplaceOptions {

   /** The index's new schema (docs/schema.md). Required when the index does not exist yet. */
   schema?: object;

   /** The replace version; the begin time when omitted. */
   replaceVersion?: number;
}

export interface GetOptions {

   /** The epoch to read; the newest when omitted. */
   epoch?: number;

   /** The searcher's claims (docs/query.md). */
   claims?: object[];
}

export type TransactionStatus =
   { state: 'pending' } |
   { state: 'applied'; epoch: number } |
   { state: 'rejected'; report: QuarantineReport };

/** Why a builder rejected a whole transaction. */
export interface QuarantineReport {
   commit: string;
   file: string;
   reason: string;
   line: number | null;
   epoch: number;
   builder: string;
}

/**
 * Opens the stores and makes the engine and the producer that the returned `Quarry`
 * shares for its lifetime. Call it once per process and keep the result.
 */
export function open(options: QuarryOptions): Promise<Quarry>;

/** One engine, with its caches, and one producer. Made by `open`. */
export class Quarry {

   private constructor();

   /** Opens a transaction against the index's live schema. The index must exist. */
   begin(indexId: string): Promise<Transaction>;

   /**
    * Opens a replace: a transaction that replaces every document of the index and, when
    * a schema is given, the schema. A replace with a schema creates an index.
    */
   beginReplace(indexId: string, options?: ReplaceOptions): Promise<Transaction>;

   /** What became of a committed transaction. */
   status(indexId: string, commitId: string): Promise<TransactionStatus>;

   /** Commits a settings change alone. Resolves with the commit ID. */
   setSettings(indexId: string, settings: Record<string, number>): Promise<string>;

   /** Runs one query. The request and the response are the JSON of docs/query.md. */
   search(request: object): Promise<object>;

   /** Lists the rewrites a search request would make, without searching. */
   suggest(request: object): Promise<object>;

   /** Reads documents by ID: `{ index, epoch, documents, reads }`. */
   get(indexId: string, ids: string[], options?: GetOptions): Promise<object>;

   /**
    * Runs the builder loop for one index until nothing is due. Resolves with one build
    * record (docs/observability.md) per epoch it committed or attempted.
    */
   build(indexId: string): Promise<object[]>;

   /**
    * Runs garbage collection for one index, serving-tier sweep included. Resolves with
    * the collection record (docs/observability.md).
    */
   gc(indexId: string): Promise<object>;
}

/**
 * A group of changes to one index that a builder applies all at once, or not at all.
 * Every version is a whole number from 0 through 2^53 - 1; the transaction's begin time
 * in milliseconds when omitted. Await each call before the next.
 */
export class Transaction {

   private constructor();

   /**
    * Adds or replaces a whole document: an upsert operation (docs/producers.md) without
    * its `op` and `version`. Rejects with `InvalidRequest` for an invalid document; the
    * transaction stays usable and the document is not added.
    */
   upsert(document: object, version?: number): Promise<void>;

   /** Deletes one document by ID. */
   delete(id: string, version?: number): Promise<void>;

   /**
    * Deletes every document that matches all the filters and whose version is less than
    * `version`.
    */
   deleteWhere(filters: object[], version?: number): Promise<void>;

   /** Records the analysis fingerprint of each field variant's tokens. */
   setAnalysis(fingerprints: Record<string, string>): Promise<void>;

   /**
    * Changes index settings (docs/builder.md) as of the epoch that applies the transaction.
    * A replace that creates an index sets them for its first epoch.
    */
   setSettings(settings: Record<string, number>): Promise<void>;

   /** Waits for every part written so far. Optional: `commit` waits too. */
   flush(): Promise<void>;

   /**
    * Writes the commit record and resolves with the commit ID, a KSUID. The transaction
    * cannot be used afterwards, whether or not the commit succeeded.
    */
   commit(): Promise<string>;
}
