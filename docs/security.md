# Security model

Quarry is a library that a trusted program calls. Quarry does not authenticate callers and
has no network API. This document tells what Quarry enforces, what the program that calls
Quarry must do, and what access to storage means.

To report a vulnerability, see [SECURITY.md](../SECURITY.md).

## The parts and who trusts whom

   * **The end user** is not trusted. An end user never calls Quarry directly.
   * **The API layer** is the program that calls Quarry: your HTTP service, or a function
     that invokes the [Lambda query host](run-modes.md#the-query-host). Quarry trusts it
     fully. It authenticates each end user and makes each request.
   * **Producers and builders** write the index. Quarry trusts them fully.
   * **Storage** holds all data. Access to storage is controlled only by the storage
     service, for example by IAM policies.

## What Quarry enforces

   * **Permissions on each result.** A search, a facet count, and a get by ID return only
     the documents that the request's claims can see. The check uses the exact rule on
     each candidate ([Permissions](formats/permissions.md)).
   * **No result when permission data is missing.** A reader refuses a segment that has no
     permission objects. A document with no audiences follows the schema's
     `defaultVisibility` ([Schema](schema.md)).
   * **Integrity of each object.** Each read is checked against a checksum
     ([Storage](storage.md#integrity)). The checksum finds damage. It is not a signature,
     so it does not stop a writer who can change the manifest.
   * **Limits on a request.** A request that is too large is refused before it does work
     ([Request](query.md#request)).
   * **Safe index IDs.** An index ID that is not one safe path segment is refused, so a
     request cannot name objects outside its index.
   * **An age limit on pinned epochs** ([Pinned epochs](query.md#pinned-epochs)).

## What the API layer must do

Quarry uses these request fields as given. Do not copy them from input that an end user
controls:

| Field | Why |
| --- | --- |
| `claims` | The claims decide which documents the caller sees. Make them from the caller's verified credentials |
| `index` | A caller that selects the index can search an index that is not for that caller |
| `pins` | A pin puts a document at a rank. Take pins from your own data. A pin does not make a hidden document visible |
| `epoch` | A pinned epoch reads an older version of the index. Accept only an epoch number that an earlier response of yours gave to the same caller |

Also do these things:

   * **Limit the cost of a request.** Quarry's limits stop a request that is too large,
     not a caller who sends many requests. Use rate limits, and set lower limits of your
     own for `k`, `depth`, filters, and wildcards if your callers are not trusted.
   * **Do not send Quarry's error text to end users.** The Lambda query host hides the
     details of storage errors. The build, task, and gc hosts, the command-line tool, and
     the library return the full text, which can contain bucket names and object keys.
   * **Analyze text before you call Quarry.** Quarry uses tokens as given
     ([Request](query.md#request)).

## What Quarry does not do

   * **A permission change is not immediate.** A change to a document's audiences takes
     effect when a build publishes it and each worker sees the new epoch, within
     `refreshSeconds` of the build ([Reader protocol](query.md#reader-protocol)). A
     request that pins an older epoch sees the older audiences until the pin's age limit.
     To stop a caller's access immediately, stop sending the claim.
   * **Permissions have no time.** A claim has no expiry in Quarry
     ([Permissions](formats/permissions.md#design)).
   * **Word lists do not follow each request's claims.** Wildcards, repair, and
     suggestions give each caller the same words. The schema's word list `scope` decides
     which documents supply those words ([Schema](schema.md)). Read that section before
     you set the scope to `all`.
   * **Quarry does not encrypt data.** Use the encryption of your storage service.

## Access to storage

   * **Read access to either bucket is read access to every document.** Permissions are
     enforced by the reader, not by storage. Give read access only to the functions that
     search ([Quarry on AWS Lambda](lambda.md#permissions)).
   * **A process that only searches needs no write access.** Make it request read-only
     sessions on the serving bucket, and let its role permit no other session
     ([S3 adapter](storage.md#s3-adapter)).
   * **Write access to the durable bucket is control of the index.** A writer can publish
     documents, audiences, and manifests. Give write access only to producers and
     builders, and deny writes that can overwrite an object
     ([S3 adapter](storage.md#s3-adapter)).
   * **Delete access is for the collector only** ([the gc host](run-modes.md#the-gc-host)
     lists the actions it needs), with two exceptions: every writer of epochs deletes
     [epoch names](builder.md#epoch-names), under `epochs/`, and a server deletes its
     [status](server.md#the-server-status).
   * **Development machines.** The local hosts refuse an S3 bucket that is not in the
     allow list ([the safety allow list](run-modes.md#the-safety-allow-list)). The Node.js
     binding has no allow list: the program that opens it selects the buckets.
