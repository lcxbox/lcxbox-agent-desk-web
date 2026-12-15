import { expect, it } from 'vitest'
import { changedFields } from './settings-payload'

it('preserves explicit false and null without writing another section', () => {
    const initial = { enabled: true as boolean | null, untouched: 4, token: 'secret' }
    expect(changedFields(initial, { enabled: false, untouched: 4 })).toEqual({ enabled: false })
    expect(changedFields(initial, { enabled: null, untouched: 4 })).toEqual({ enabled: null })
    expect(changedFields({enabled: null as boolean | null}, {enabled: true})).toEqual({ enabled: true })
})

it('omits unchanged nested values and preserves an explicit empty list', () => {
    const draft = {interfaces: [{listen: 'addr'}]}
    expect(changedFields(draft, structuredClone(draft))).toEqual({})
    expect(changedFields(draft, {interfaces: [] as typeof draft.interfaces})).toEqual({interfaces: []})
})
