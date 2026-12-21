import assert from 'node:assert/strict'
import { readFile } from 'node:fs/promises'
import test from 'node:test'
import { parse } from '@vue/compiler-sfc'
import { parse as parseTemplate } from '@vue/compiler-dom'

test('dashboard and storage render ordinary content without inert HTML templates', async () => {
  for (const name of ['Dashboard', 'Storage']) {
    const source = await readFile(new URL(`../src/pages/${name}.vue`, import.meta.url), 'utf8')
    const { descriptor } = parse(source)
    const ast = parseTemplate(descriptor.template.content)
    const visit = node => {
      if (node.tag === 'template') {
        assert.ok(node.props.some(prop => ['if', 'else', 'else-if', 'for', 'slot'].includes(prop.name)),
          `${name} contains a bare HTML template that hides its children`)
      }
      for (const child of node.children || []) if (typeof child === 'object') visit(child)
    }
    visit(ast)
  }
})
