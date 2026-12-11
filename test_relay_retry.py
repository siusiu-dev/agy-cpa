"""Unit and local HTTP relay tests for transient 400 retries and context-limit recovery."""
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
import unittest

import agy_cpa
from agy_cpa import (
    MAX_BAD_REQUEST_RETRIES,
    apply_proactive_output_cap,
    is_retryable_context_limit_error,
    is_retryable_cpa_error,
    is_retryable_transient_bad_request,
    make_relay_handler,
    shrink_gemini_request_body,
)


class RelayRetryTests(unittest.TestCase):
    def test_is_retryable_cpa_error_classification(self):
        msg = (
            b'{"error":{"message":"gpt-6.1-sol requires Responses for tool calls; '
            b'this account only supports Chat Completions"}}'
        )
        self.assertTrue(is_retryable_cpa_error(400, msg))
        self.assertTrue(is_retryable_cpa_error(400, b'THIS ACCOUNT ONLY SUPPORTS CHAT COMPLETIONS'))
        self.assertFalse(is_retryable_cpa_error(400, b'{"error":{"message":"invalid argument"}}'))
        self.assertFalse(is_retryable_cpa_error(400, b''))
        self.assertFalse(is_retryable_cpa_error(500, msg))
        self.assertFalse(is_retryable_cpa_error(200, msg))

    def test_is_retryable_context_limit_error_classification(self):
        msg = (
            b'{"error":{"code":"BAD_REQUEST","message":"The request body was rejected by the upstream '
            b'provider as invalid (malformed messages, missing or wrong fields). Upstream detail: '
            b'Please reduce the number of tokens in the input messages or the completion to fit within the limit."}}'
        )
        self.assertTrue(is_retryable_context_limit_error(400, msg))
        self.assertTrue(is_retryable_context_limit_error(400, b'error: context_length_exceeded'))
        self.assertFalse(is_retryable_context_limit_error(400, b'{"error":{"message":"invalid syntax"}}'))
        self.assertFalse(is_retryable_context_limit_error(500, msg))

    def test_apply_proactive_output_cap(self):
        small = json.dumps({
            'contents': [{'role': 'user', 'parts': [{'text': 'hi'}]}],
            'generationConfig': {'maxOutputTokens': 65536},
        }).encode('utf-8')
        self.assertEqual(apply_proactive_output_cap(small), small)

        large = json.dumps({
            'contents': [{'role': 'user', 'parts': [{'text': 'x' * 2_600_000}]}],
            'generationConfig': {'maxOutputTokens': 65536},
        }).encode('utf-8')
        capped = json.loads(apply_proactive_output_cap(large))
        self.assertEqual(capped['generationConfig']['maxOutputTokens'], 16384)

        extreme = json.dumps({
            'contents': [{'role': 'user', 'parts': [{'text': 'x' * 3_500_000}]}],
            'generationConfig': {'maxOutputTokens': 65536},
        }).encode('utf-8')
        capped_ext = json.loads(apply_proactive_output_cap(extreme))
        self.assertEqual(capped_ext['generationConfig']['maxOutputTokens'], 8192)

    def test_shrink_gemini_payload_preserves_pairing_and_signatures(self):
        turns = [{'role': 'user', 'parts': [{'text': 'GOAL_ANCHOR'}]}]
        for idx in range(6):
            turns.append({'role': 'model', 'parts': [
                {'thought': True, 'text': 'think', 'thoughtSignature': 'sig_' + str(idx)},
                {'functionCall': {'name': 'read_file', 'args': {'Path': f'f{idx}'}}},
            ]})
            turns.append({'role': 'user', 'parts': [
                {'functionResponse': {'name': 'read_file', 'response': {'output': ('D' * 6000) + f'_END_{idx}'}}},
            ]})
        turns.append({'role': 'user', 'parts': [{'text': 'SUMMARIZE_NOW'}]})
        raw = json.dumps({
            'contents': turns,
            'generationConfig': {'maxOutputTokens': 65536},
        }).encode('utf-8')

        # First pass drops maxOutputTokens to 4096 without dropping turns.
        step1_bytes = shrink_gemini_request_body(raw)
        step1 = json.loads(step1_bytes)
        self.assertEqual(step1['generationConfig']['maxOutputTokens'], 4096)
        self.assertEqual(len(step1['contents']), len(turns))

        # Second pass trims oldest middle turns while keeping goal + valid user/tool boundaries.
        step2_bytes = shrink_gemini_request_body(step1_bytes)
        step2 = json.loads(step2_bytes)
        self.assertLess(len(step2['contents']), len(turns))
        self.assertEqual(step2['contents'][0]['parts'][0]['text'], 'GOAL_ANCHOR')
        self.assertEqual(step2['contents'][-1]['parts'][0]['text'], 'SUMMARIZE_NOW')
        # Turn right after GOAL_ANCHOR must not be an orphan functionResponse.
        self.assertEqual(step2['contents'][1]['role'], 'user')
        self.assertFalse(any('functionResponse' in p for p in step2['contents'][1]['parts']))

        # Single giant summarization turn still shrinks while preserving head, tail, and thoughtSignature.
        single_turn = json.dumps({
            'contents': [{'role': 'user', 'parts': [
                {'text': 'HEAD_INSTRUCTIONS ' + ('A' * 30000) + ' TAIL_SUMMARIZE_PROMPT'},
                {'text': 'note', 'thoughtSignature': 'B' * 15000},
            ]}],
            'generationConfig': {'maxOutputTokens': 4096},
        }).encode('utf-8')
        shrunk_single = json.loads(shrink_gemini_request_body(single_turn))
        text_part = shrunk_single['contents'][0]['parts'][0]['text']
        self.assertTrue(text_part.startswith('HEAD_INSTRUCTIONS'))
        self.assertTrue(text_part.endswith('TAIL_SUMMARIZE_PROMPT'))
        self.assertIn('truncated middle', text_part)
        self.assertEqual(shrunk_single['contents'][0]['parts'][1]['thoughtSignature'], 'B' * 15000)

    def _run_relay_request(self, handler_fn, payload=None):
        seen = []

        class MockCPA(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                length = int(self.headers.get('Content-Length', 0))
                raw = self.rfile.read(length)
                seen.append((self.path, json.loads(raw)))
                status, content_type, body = handler_fn(len(seen), seen[-1][1])
                self.send_response(status)
                self.send_header('Content-Type', content_type)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        upstream = ThreadingHTTPServer(('127.0.0.1', 0), MockCPA)
        threading.Thread(target=upstream.serve_forever, daemon=True).start()
        token = 'test-relay-token'
        handler_cls = make_relay_handler(
            upstream=f'http://127.0.0.1:{upstream.server_port}',
            key='test-cpa-key',
            token=token,
            planner='gpt-6.1-sol',
            executor='deepseek-v4-1-flash-1017',
        )
        relay = ThreadingHTTPServer(('127.0.0.1', 0), handler_cls)
        relay.daemon_threads = True
        threading.Thread(target=relay.serve_forever, daemon=True).start()
        try:
            conn = http.client.HTTPConnection('127.0.0.1', relay.server_port, timeout=10)
            try:
                req_body = payload if payload is not None else {'contents': [{'role': 'user', 'parts': [{'text': 'hi'}]}]}
                conn.request(
                    'POST',
                    '/v1beta/models/gemini-2.5-pro-worker:streamGenerateContent?alt=sse',
                    body=json.dumps(req_body).encode('utf-8'),
                    headers={'Content-Type': 'application/json', 'x-goog-api-key': token},
                )
                resp = conn.getresponse()
                return resp.status, resp.read(), seen
            finally:
                conn.close()
        finally:
            relay.shutdown()
            relay.server_close()
            upstream.shutdown()
            upstream.server_close()

    def test_retries_chat_completions_only_400_until_200_sse(self):
        err = (
            b'{"error":{"message":"gpt-6.1-sol requires Responses for tool calls; '
            b'this account only supports Chat Completions"}}'
        )
        sse_ok = b'data: {"candidates":[{"content":{"parts":[{"text":"OK"}]}}]}\n\n'

        def respond(attempt, _body):
            if attempt <= 2:
                return 400, 'application/json', err
            return 200, 'text/event-stream', sse_ok

        status, body, calls = self._run_relay_request(respond)
        self.assertEqual(status, 200)
        self.assertEqual(body, sse_ok)
        self.assertEqual(len(calls), 3)

    def test_non_retryable_400_returns_immediately_without_retry(self):
        err = b'{"error":{"message":"invalid argument"}}'
        status, body, calls = self._run_relay_request(lambda _a, _b: (400, 'application/json', err))
        self.assertEqual(status, 400)
        self.assertEqual(body, err)
        self.assertEqual(len(calls), 1)

    def test_recovers_from_context_limit_400_across_budget_and_trim_passes(self):
        err = (
            b'{"error":{"code":"BAD_REQUEST","message":"The request body was rejected by the upstream provider as '
            b'invalid (malformed messages, missing or wrong fields). Upstream detail: Please reduce the number of '
            b'tokens in the input messages or the completion to fit within the limit.","type":"invalid_request_error"}}'
        )
        sse_ok = b'data: {"candidates":[{"content":{"parts":[{"text":"SUMMARY_OK"}]}}]}\n\n'
        big_req = {
            'contents': [{'role': 'user', 'parts': [{'text': 'START ' + ('Z' * 40000) + ' END_SUMMARIZE'}]}],
            'generationConfig': {'maxOutputTokens': 65536},
        }

        def respond(_attempt, body):
            max_out = body['generationConfig']['maxOutputTokens']
            text_len = len(body['contents'][0]['parts'][0]['text'])
            if max_out > 4096 or text_len > 30000:
                return 400, 'application/json', err
            return 200, 'text/event-stream', sse_ok

        status, body, calls = self._run_relay_request(respond, payload=big_req)
        self.assertEqual(status, 200)
        self.assertEqual(body, sse_ok)
        self.assertEqual(len(calls), 3)
        self.assertEqual(calls[0][1]['generationConfig']['maxOutputTokens'], 65536)
        self.assertEqual(calls[1][1]['generationConfig']['maxOutputTokens'], 4096)
        self.assertLess(len(calls[2][1]['contents'][0]['parts'][0]['text']), 30000)

    def test_is_retryable_transient_bad_request_classification(self):
        vilao_err = (
            b'{"error":{"code":"BAD_REQUEST","message":"The request body was rejected by the upstream '
            b'provider as invalid (malformed messages, missing or wrong fields). Upstream detail: '
            b'Bad Request","type":"invalid_request_error"}}'
        )
        cyrus_err = (
            b'{"error":{"message":"[400]: {\\"status_code\\":400,\\"message\\":\\"Bad Request\\"}",'
            b'"type":"invalid_request_error","code":"bad_request"}}'
        )
        cyrus_reordered = b'{"error":{"message":"[400]: {\\"message\\":\\"Bad Request\\",\\"status_code\\":400}"}}'
        plain_bare = b'{"error":{"message":"Bad Request","type":"invalid_request_error"}}'
        status_bare = b'{"status_code":400,"message":"Bad Request"}'

        self.assertTrue(is_retryable_transient_bad_request(400, vilao_err))
        self.assertTrue(is_retryable_transient_bad_request(400, cyrus_err))
        self.assertTrue(is_retryable_transient_bad_request(400, cyrus_reordered))
        self.assertTrue(is_retryable_transient_bad_request(400, plain_bare))
        self.assertTrue(is_retryable_transient_bad_request(400, status_bare))

        # Detailed 400s (token limit, schema/field error, signature error) must NOT match.
        token_limit_err = (
            b'{"error":{"code":"BAD_REQUEST","message":"The request body was rejected by the upstream '
            b'provider as invalid (malformed messages, missing or wrong fields). Upstream detail: '
            b'Please reduce the number of tokens in the input messages or the completion to fit within the limit."}}'
        )
        detailed_upstream = (
            b'{"error":{"code":"BAD_REQUEST","message":"The request body was rejected by the upstream '
            b'provider as invalid. Upstream detail: Bad Request: missing field tools"}}'
        )
        detailed_nested = (
            b'{"error":{"message":"[400]: {\\"status_code\\":400,\\"message\\":\\"Bad Request: invalid schema\\"}"}}'
        )
        self.assertFalse(is_retryable_transient_bad_request(400, token_limit_err))
        self.assertFalse(is_retryable_transient_bad_request(400, detailed_upstream))
        self.assertFalse(is_retryable_transient_bad_request(400, detailed_nested))
        self.assertFalse(is_retryable_transient_bad_request(400, b'{"error":{"message":"invalid argument"}}'))
        self.assertFalse(is_retryable_transient_bad_request(400, b'{"error":{"message":"Corrupted thought signature."}}'))
        self.assertFalse(is_retryable_transient_bad_request(400, b''))
        self.assertFalse(is_retryable_transient_bad_request(500, vilao_err))
        self.assertFalse(is_retryable_transient_bad_request(200, vilao_err))

    def test_retries_bare_upstream_bad_request_400_through_streak_until_200_sse(self):
        vilao_err = (
            b'{"error":{"code":"BAD_REQUEST","message":"The request body was rejected by the upstream '
            b'provider as invalid (malformed messages, missing or wrong fields). Upstream detail: '
            b'Bad Request","type":"invalid_request_error"}}'
        )
        sse_ok = b'data: {"candidates":[{"content":{"parts":[{"text":"OK"}]}}]}\n\n'
        req = {
            'contents': [{'role': 'user', 'parts': [{'text': 'keep untouched'}]}],
            'generationConfig': {'maxOutputTokens': 32768},
        }
        orig_step = agy_cpa.TRANSIENT_400_BACKOFF_STEP
        agy_cpa.TRANSIENT_400_BACKOFF_STEP = 0.0
        try:
            def respond(attempt, _body):
                if attempt <= 6:
                    return 400, 'application/json', vilao_err
                return 200, 'text/event-stream', sse_ok

            status, body, calls = self._run_relay_request(respond, payload=req)
            self.assertEqual(status, 200)
            self.assertEqual(body, sse_ok)
            self.assertEqual(len(calls), 7)
            for _path, sent_payload in calls:
                self.assertEqual(sent_payload, req)
        finally:
            agy_cpa.TRANSIENT_400_BACKOFF_STEP = orig_step

    def test_bare_upstream_bad_request_400_stops_after_retry_budget(self):
        cyrus_err = (
            b'{"error":{"message":"[400]: {\\"status_code\\":400,\\"message\\":\\"Bad Request\\"}",'
            b'"type":"invalid_request_error","code":"bad_request"}}'
        )
        orig_step = agy_cpa.TRANSIENT_400_BACKOFF_STEP
        agy_cpa.TRANSIENT_400_BACKOFF_STEP = 0.0
        try:
            status, body, calls = self._run_relay_request(lambda _a, _b: (400, 'application/json', cyrus_err))
            self.assertEqual(status, 400)
            self.assertEqual(body, cyrus_err)
            self.assertEqual(len(calls), 1 + MAX_BAD_REQUEST_RETRIES)
        finally:
            agy_cpa.TRANSIENT_400_BACKOFF_STEP = orig_step

    def test_detailed_upstream_bad_request_400_returns_immediately_without_retry(self):
        err = (
            b'{"error":{"code":"BAD_REQUEST","message":"The request body was rejected by the upstream '
            b'provider as invalid. Upstream detail: Bad Request: invalid tool schema"}}'
        )
        status, body, calls = self._run_relay_request(lambda _a, _b: (400, 'application/json', err))
        self.assertEqual(status, 400)
        self.assertEqual(body, err)
        self.assertEqual(len(calls), 1)


if __name__ == '__main__':
    unittest.main()
