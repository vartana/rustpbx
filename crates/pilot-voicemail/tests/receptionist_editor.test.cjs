// Run with Node 22 and jsdom@26 on NODE_PATH. All requests stay in memory.
const { test } = require('node:test')
const assert = require('node:assert/strict')
const { readFileSync } = require('node:fs')
const { join } = require('node:path')
const { JSDOM } = require('jsdom')

const template = readFileSync(
  join(__dirname, '../assets/templates/ai_receptionist.html'), 'utf8',
).split('{% block content %}')[1]

for (const kind of ['handoff', 'answer']) {
  test('add and publish a new ' + kind, async (t) => {
    const destinations = ['9901', '9902'].map(id => ({
      id, label: id, target: { extension: id },
    }))
    let profile = { destinations, qa: [{ question: 'When?', answer: 'Today' }] }
    const { window } = new JSDOM(template, {
      runScripts: 'dangerously',
      beforeParse(w) {
        w.fetch = async (_, options) => {
          if (options.method === 'PUT') profile = JSON.parse(options.body)
          return { ok: true, json: async () => ({
            profile, voices: [], destinations: {
              extensions: destinations.map(({ id }) => ({ id })),
              queues: [{ id: 'sales', name: 'Sales' }],
            },
          }) }
        }
      },
    })
    t.after(() => window.close())
    const doc = window.document
    const get = id => doc.getElementById(id)
    const tick = () => new Promise(resolve => setImmediate(resolve))
    const handoff = kind === 'handoff'
    const add = get(handoff ? 'add-destination' : 'add-qa')
    assert.equal(add.disabled, true)
    await tick()
    add.click()
    const selector = handoff ? '.destination-row' : '.qa-row'
    const rows = () => [...doc.querySelectorAll(selector)]
    assert.equal(rows().length, handoff ? 3 : 2)
    const fields = [...rows().at(-1).querySelectorAll('input,select,textarea')]
    assert.ok(fields.every(field => !field.disabled))
    assert.equal(doc.activeElement, fields[0])
    const values = handoff ? ['Sales', 'queue:sales', 'quotes', 'New leads'] : ['Where?', 'Phoenix']
    fields.forEach((field, i) => {
      field.value = values[i]
      field.dispatchEvent(new window.Event('input'))
    })
    get('receptionist-form').requestSubmit()
    assert.ok(fields.every(field => field.disabled))
    await tick()
    assert.equal(add.disabled, false)
    const saved = [...rows().at(-1).querySelectorAll('input,select,textarea')]
    assert.deepEqual(saved.map(field => field.value), values)
    assert.ok(saved.every(field => !field.disabled))
    assert.equal(profile.destinations.length, handoff ? 3 : 2)
    assert.equal(profile.qa.length, handoff ? 1 : 2)
  })
}
