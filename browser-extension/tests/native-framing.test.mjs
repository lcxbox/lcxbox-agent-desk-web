import test from 'node:test';
import assert from 'node:assert/strict';
import { createChunkAssembler } from '../src/native-framing.js';

test('reassembles multi-chunk payload even when multi-byte UTF-8 spans chunks', () => {
    const assembler = createChunkAssembler();
    const payload = {
        schema_version: 1,
        type: 'request',
        request_id: 'req-utf8',
        text: '你好世界🚀—éà',
    };
    const utf8 = Buffer.from(JSON.stringify(payload), 'utf8');
    // Split deliberately inside multi-byte UTF-8 sequence.
    const splitAt = utf8.indexOf(Buffer.from('你好', 'utf8')) + 2;
    const first = assembler.push({
        schema_version: 1,
        type: 'chunk',
        stream_id: 's1',
        index: 0,
        total: 2,
        data_base64: utf8.subarray(0, splitAt).toString('base64'),
    });
    assert.equal(first, null);
    const second = assembler.push({
        schema_version: 1,
        type: 'chunk',
        stream_id: 's1',
        index: 1,
        total: 2,
        data_base64: utf8.subarray(splitAt).toString('base64'),
    });
    assert.deepEqual(second.message, payload);
});

test('passes through unchunked envelopes when idle', () => {
    const assembler = createChunkAssembler();
    const ack = { schema_version: 1, type: 'hello_ack' };
    const out = assembler.push(ack);
    assert.deepEqual(out.message, ack);
});

test('rejects out-of-order, interleaved, invalid UTF-8, invalid base64 and oversized chunks', () => {
    const a1 = createChunkAssembler();
    assert.throws(() => a1.push({
        schema_version: 1,
        type: 'chunk',
        stream_id: 's1',
        index: 1,
        total: 2,
        data_base64: Buffer.from('abc', 'utf8').toString('base64'),
    }), /unexpected_chunk_index/);

    const a2 = createChunkAssembler();
    a2.push({
        schema_version: 1,
        type: 'chunk',
        stream_id: 's1',
        index: 0,
        total: 2,
        data_base64: Buffer.from('{"a":', 'utf8').toString('base64'),
    });
    assert.throws(() => a2.push({
        schema_version: 1,
        type: 'chunk',
        stream_id: 's2',
        index: 1,
        total: 2,
        data_base64: Buffer.from('1}', 'utf8').toString('base64'),
    }), /chunk_sequence_mismatch/);

    const a3 = createChunkAssembler();
    assert.throws(() => a3.push({
        schema_version: 1,
        type: 'chunk',
        stream_id: 's1',
        index: 0,
        total: 1,
        data_base64: 'not*base64',
    }), /invalid_chunk_base64/);

    const a4 = createChunkAssembler();
    assert.throws(() => a4.push({
        schema_version: 1,
        type: 'chunk',
        stream_id: 's1',
        index: 0,
        total: 1,
        data_base64: Buffer.from([0xff, 0xfe]).toString('base64'),
    }));

    const a5 = createChunkAssembler({ maxMessageBytes: 10 });
    assert.throws(() => a5.push({
        schema_version: 1,
        type: 'chunk',
        stream_id: 's1',
        index: 0,
        total: 1,
        data_base64: Buffer.from('{"oversized":true}', 'utf8').toString('base64'),
    }), /message_too_large/);
});
