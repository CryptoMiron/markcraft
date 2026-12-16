import { test, expect } from 'bun:test'
import { imageAllowed } from './images.js'

test('относительный путь разрешён', () => {
  expect(imageAllowed('pic.png')).toBe(true)
  expect(imageAllowed('./docs/pic.png')).toBe(true)
  expect(imageAllowed('../pic.png')).toBe(true)
})

test('абсолютный путь и file: разрешены', () => {
  expect(imageAllowed('/home/u/pic.png')).toBe(true)
  expect(imageAllowed('file:///home/u/pic.png')).toBe(true)
  expect(imageAllowed('FILE:///tmp/pic.png')).toBe(true)
})

test('сетевые схемы запрещены', () => {
  expect(imageAllowed('http://example.com/pixel.png')).toBe(false)
  expect(imageAllowed('https://example.com/pixel.png')).toBe(false)
  expect(imageAllowed('//cdn.example.com/pixel.png')).toBe(false)
})

test('прочие схемы запрещены', () => {
  expect(imageAllowed('data:image/png;base64,AAAA')).toBe(false)
  expect(imageAllowed('javascript:alert(1)')).toBe(false)
  expect(imageAllowed('ftp://example.com/pic.png')).toBe(false)
})
