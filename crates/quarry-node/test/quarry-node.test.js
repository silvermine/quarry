'use strict';

const assert = require('node:assert/strict'),
      { mkdtemp, rm } = require('node:fs/promises'),
      os = require('node:os'),
      path = require('node:path'),
      { after, before, test } = require('node:test'),
      { open } = require('..');

const INDEX = 'articles',
      KSUID = /^[0-9A-Za-z]{27}$/;

const SCHEMA = {
   fields: {
      title: {
         kind: 'text',
         unit: 'document',
         variants: {
            exact: { weight: 1.0, positions: true, exact: true, wordCounts: true },
         },
      },
      tag: { kind: 'keyword', fast: true, indexed: true },
   },
   stored: [ 'title' ],
};

function makeDocument(id, title, tags) {
   return {
      id,
      fields: { title: { exact: title.toLowerCase().split(' ') }, tag: tags },
      stored: { title },
   };
}

function hasCode(code) {
   return (error) => {
      assert.ok(error instanceof Error);
      assert.equal(error.code, code, error.message);
      return true;
   };
}

async function listHitIds(quarry, word) {
   const response = await quarry.search({ index: INDEX, tokens: { exact: [ word ] } });

   return response.hits.map((hit) => { return hit.id; }).sort();
}

let dataDirectory, quarry;

before(async () => {
   dataDirectory = await mkdtemp(path.join(os.tmpdir(), 'quarry-node-'));
   quarry = await open({ dataDirectory, cacheMb: 16 });
});

after(async () => {
   await rm(dataDirectory, { recursive: true, force: true });
});

test('refuses options that name no store, or both kinds', async () => {
   await assert.rejects(open({}), hasCode('InvalidArg'));
   await assert.rejects(open({ dataDirectory, durableBucket: 'durable' }), hasCode('InvalidArg'));
   await assert.rejects(open({ dataDirectory, diskCacheMb: 16 }), hasCode('InvalidArg'));
   await assert.rejects(open({ dataDirectory, cacheMegabytes: 16 }), hasCode('InvalidArg'));
   await assert.rejects(open(undefined), hasCode('InvalidArg'));
   await assert.rejects(quarry.get(INDEX, [ 'ferry' ], { epoch: 1.5 }), hasCode('InvalidArg'));
   await assert.rejects(quarry.get(INDEX, [ 'ferry' ], { version: 1 }), hasCode('InvalidArg'));
});

test('reports an index that does not exist yet', async () => {
   await assert.rejects(quarry.begin('missing'), hasCode('InvalidRequest'));
   await assert.rejects(quarry.beginReplace('missing'), hasCode('InvalidRequest'));
   await assert.rejects(quarry.search({ index: 'missing', tokens: { exact: [ 'harbor' ] } }), hasCode('NotFound'));
});

test('commits a replace, builds it, and reads it back', async () => {
   const transaction = await quarry.beginReplace(INDEX, { schema: SCHEMA });

   await transaction.upsert(makeDocument('bridge', 'Storm Closes Harbor Bridge', [ 'news' ]));
   await assert.rejects(
      transaction.upsert({ id: 'invalid', fields: { subtitle: { exact: [ 'harbor' ] } } }),
      hasCode('InvalidRequest')
   );
   await assert.rejects(transaction.upsert(makeDocument('late', 'Harbor', []), 1.5), hasCode('InvalidArg'));
   await transaction.upsert(makeDocument('ferry', 'Harbor Ferry Returns', [ 'news', 'travel' ]));

   const commitId = await transaction.commit();

   assert.match(commitId, KSUID);
   assert.deepEqual(await quarry.status(INDEX, commitId), { state: 'pending' });
   await assert.rejects(transaction.upsert(makeDocument('after', 'Harbor', [])), hasCode('InvalidArg'));
   await assert.rejects(transaction.commit(), hasCode('InvalidArg'));

   const records = await quarry.build(INDEX);

   assert.ok(Array.isArray(records) && records.length > 0);

   const status = await quarry.status(INDEX, commitId);

   assert.equal(status.state, 'applied');
   assert.ok(Number.isInteger(status.epoch) && status.epoch > 0);

   assert.deepEqual(await listHitIds(quarry, 'harbor'), [ 'bridge', 'ferry' ]);
   assert.deepEqual(await listHitIds(quarry, 'ferry'), [ 'ferry' ]);

   const got = await quarry.get(INDEX, [ 'ferry', 'invalid' ], { epoch: status.epoch });

   assert.equal(got.index, INDEX);
   assert.equal(got.epoch, status.epoch);
   assert.equal(got.documents.length, 1);
   assert.equal(got.documents[0].id, 'ferry');
   assert.deepEqual(got.documents[0].stored, { title: 'Harbor Ferry Returns' });
});

test('commits changes to the index, and maintains it', async () => {
   const transaction = await quarry.begin(INDEX);

   await transaction.upsert(makeDocument('tide', 'Harbor Tide Tables', [ 'travel' ]));
   await transaction.delete('bridge');
   await transaction.setAnalysis({ 'title.exact': 'v1:0123456789abcdef' });
   await transaction.setSettings({ maxOpsPerEpoch: 5000 });
   await assert.rejects(transaction.setSettings({ maxOpsPerEpoch: 1 }), { code: 'InvalidRequest' });
   await transaction.flush();

   const commitId = await transaction.commit();

   await quarry.build(INDEX);
   assert.equal((await quarry.status(INDEX, commitId)).state, 'applied');

   // A long-lived engine lists the commit log again only once per refresh interval, so a
   // new one reads the newest epoch.
   const reader = await open({ dataDirectory });

   assert.deepEqual(await listHitIds(reader, 'harbor'), [ 'ferry', 'tide' ]);

   const suggested = await reader.suggest({ index: INDEX, tokens: { exact: [ 'harbor' ] } });

   assert.equal(suggested.index, INDEX);
   assert.match(await quarry.setSettings(INDEX, { refreshSeconds: 30 }), KSUID);
   await assert.rejects(quarry.setSettings(INDEX, { noSuchSetting: 1 }), hasCode('InvalidRequest'));

   const filtered = await quarry.begin(INDEX);

   await filtered.deleteWhere([ { field: 'tag', anyOf: [ 'travel' ] } ]);
   await assert.rejects(filtered.deleteWhere([ { field: 'title', anyOf: [ 'x' ] } ]), hasCode('InvalidRequest'));
   await filtered.commit();
   await quarry.build(INDEX);

   assert.deepEqual(await listHitIds(await open({ dataDirectory }), 'harbor'), []);

   const collection = await quarry.gc(INDEX);

   assert.equal(collection.indexId, INDEX);
   assert.equal(collection.mode, 'local');
});
