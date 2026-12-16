// k6 run test.js, with -e URL=http://127.0.0.1:18200 from outside the project.
import http from 'k6/http'
import { check } from 'k6'
import { Counter } from 'k6/metrics'

const url = __ENV.URL || 'http://api:8080'
const path = __ENV.PATHNAME || '/work'
const answered = new Counter('answered')
const thresholds = { http_req_failed: ['rate<0.01'], checks: ['rate>0.99'] }
// A threshold makes k6 show the count of that replica.
for (let i = 1; i <= 8; i++) thresholds[`answered{replica:api-${i}}`] = ['count>=0']

export const options = {
  vus: Number(__ENV.VUS || 50),
  duration: __ENV.TIME || '15s',
  thresholds,
  summaryTrendStats: ['avg', 'med', 'p(95)', 'max'],
  // `api` is the address of every replica: take them in turn, and see new ones within a second.
  dns: { ttl: '1s', select: 'roundRobin' },
}

export default function () {
  // As real clients do, connect anew now and then: new replicas get new connections only.
  const res = http.get(url + path, Math.random() < 0.02 ? { headers: { Connection: 'close' } } : {})
  const ok = check(res, { 'status is 200': r => r.status === 200 })
  if (ok) answered.add(1, { replica: res.json('replica') })
}
