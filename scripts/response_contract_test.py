"""Offline regression checks for the two-server OpenAPI audit."""
import unittest
from types import SimpleNamespace

from response_contract import audit


def reply(status=200, body=b'{"n":1}', mime='application/json; charset=utf-8'):
    return SimpleNamespace(status=status, body=body, headers={'content-type': mime})


def compare(*pairs):
    schema = {'type': 'object', 'required': ['n'], 'properties': {'n': {'type': 'integer'}}}
    operation = {'operationId': 'Example', 'responses': {
        '200': {'content': {'application/json': {'schema': {'$ref': '#/components/schemas/Example'}},
                            'audio/*': {'schema': {'type': 'string', 'format': 'binary'}}}},
        '204': {},
    }}
    spec = {'paths': {'/example': {'get': operation}}, 'components': {'schemas': {'Example': schema}}}
    case = SimpleNamespace(method='GET', route='/example', case_id='example')
    return audit([{'result': {'case': case, 'jelly_response': jelly, 'upstream_response': upstream}}
                  for jelly, upstream in pairs], spec)


class AuditTest(unittest.TestCase):
    def test_contract_is_independent_of_reference(self):
        result = compare((reply(), reply(500)), (reply(400), reply(400)), (reply(404), reply(500)),
                         (reply(404), reply()), (reply(404), reply(401)))
        self.assertEqual(result['counts'], {'conforming': 1, 'shared': 1, 'jelly_only': 3})
        self.assertEqual(result['jelly_only_by_reference'],
                         {'upstream_5xx': 1, 'upstream_conforming': 1, 'upstream_other': 1})
        self.assertEqual(result['findings'][2]['upstream_status'], 500)

    def test_payloads(self):
        result = compare(*[(response, reply()) for response in (
            reply(body=b'{"n":"secret"}'), reply(body=b'null'), reply(body=b'{'),
            reply(204, b'x'), reply(mime='video/mp4'), reply(0))])
        self.assertNotIn('secret', str(result))
        self.assertEqual([f['jelly'] for f in result['findings']],
                         ['$.n failed type', '$ failed type', 'invalid JSON', 'body on 204',
                          'unexpected content type video/mp4', 'transport'])

    def test_binary_and_empty(self):
        result = compare((reply(204, b''), reply()), (reply(200, b'\xff', 'audio/mp4'), reply()))
        self.assertEqual(result['counts'], {'conforming': 2, 'shared': 0, 'jelly_only': 0})


if __name__ == '__main__':
    unittest.main()
