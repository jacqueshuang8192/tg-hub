/**
 * 零外部依赖的纯 TypeScript 标准 QR Code（ISO/IEC 18004）SVG 生成器。
 *
 * 支持 Version 1–6、Byte 模式、Error Correction Level M（最高 106 字节 UTF-8 载荷，
 * 完整覆盖 Telegram `tg://login?token=...` 约 58 字节扫码 URI），内置 GF(256)
 * Reed-Solomon 纠错编码、多块交织与 8 种掩码惩罚分最优选择。
 */

interface VersionSpec {
  version: number
  size: number
  /** 每块数据码字数 */
  dataCwPerBlock: number
  /** 每块纠错码字数 */
  ecCwPerBlock: number
  /** 纠错块数量 */
  blocks: number
  /** 对齐图形中心坐标 */
  alignCenters: number[]
}

// ISO/IEC 18004 Table 9 (Error Correction Level M, Version 1–6; 无需 18-bit 版本信息区)
const VERSION_SPECS_M: VersionSpec[] = [
  { version: 1, size: 21, dataCwPerBlock: 16, ecCwPerBlock: 10, blocks: 1, alignCenters: [] },
  { version: 2, size: 25, dataCwPerBlock: 28, ecCwPerBlock: 16, blocks: 1, alignCenters: [6, 18] },
  { version: 3, size: 29, dataCwPerBlock: 44, ecCwPerBlock: 26, blocks: 1, alignCenters: [6, 22] },
  { version: 4, size: 33, dataCwPerBlock: 32, ecCwPerBlock: 18, blocks: 2, alignCenters: [6, 26] },
  { version: 5, size: 37, dataCwPerBlock: 43, ecCwPerBlock: 24, blocks: 2, alignCenters: [6, 30] },
  { version: 6, size: 41, dataCwPerBlock: 27, ecCwPerBlock: 16, blocks: 4, alignCenters: [6, 34] },
]

// GF(256) with primitive polynomial x^8 + x^4 + x^3 + x^2 + 1 (0x11d)
const GF_EXP = new Uint8Array(512)
const GF_LOG = new Uint8Array(256)
{
  let x = 1
  for (let i = 0; i < 255; i++) {
    GF_EXP[i] = x
    GF_LOG[x] = i
    x <<= 1
    if (x & 0x100) x ^= 0x11d
  }
  for (let i = 255; i < 512; i++) {
    GF_EXP[i] = GF_EXP[i - 255]
  }
}

function gfMul(a: number, b: number): number {
  if (a === 0 || b === 0) return 0
  return GF_EXP[GF_LOG[a] + GF_LOG[b]]
}

function rsGeneratorPoly(degree: number): Uint8Array {
  let poly = new Uint8Array([1])
  for (let i = 0; i < degree; i++) {
    const next = new Uint8Array(poly.length + 1)
    const root = GF_EXP[i]
    for (let j = 0; j < poly.length; j++) {
      next[j] ^= poly[j]
      next[j + 1] ^= gfMul(poly[j], root)
    }
    poly = next
  }
  return poly
}

function rsComputeEcc(data: Uint8Array, ecCount: number): Uint8Array {
  const gen = rsGeneratorPoly(ecCount)
  const rem = new Uint8Array(ecCount)
  for (let i = 0; i < data.length; i++) {
    const factor = data[i] ^ rem[0]
    rem.copyWithin(0, 1)
    rem[ecCount - 1] = 0
    if (factor !== 0) {
      for (let j = 0; j < ecCount; j++) {
        rem[j] ^= gfMul(gen[j + 1], factor)
      }
    }
  }
  return rem
}

/** 计算 ECC Level M (bits = 00) 与掩码 `mask` (0..7) 对应的 15-bit 格式信息（含 BCH 校验与 0x5412 掩码）。 */
function computeFormatBitsM(mask: number): number {
  const data = (0b00 << 3) | (mask & 0x7)
  let rem = data << 10
  for (let i = 14; i >= 10; i--) {
    if ((rem >> i) & 1) {
      rem ^= 0x537 << (i - 10)
    }
  }
  return ((data << 10) | rem) ^ 0x5412
}

function maskPredicate(mask: number, r: number, c: number): boolean {
  switch (mask) {
    case 0:
      return (r + c) % 2 === 0
    case 1:
      return r % 2 === 0
    case 2:
      return c % 3 === 0
    case 3:
      return (r + c) % 3 === 0
    case 4:
      return (Math.floor(r / 2) + Math.floor(c / 3)) % 2 === 0
    case 5:
      return ((r * c) % 2) + ((r * c) % 3) === 0
    case 6:
      return (((r * c) % 2) + ((r * c) % 3)) % 2 === 0
    case 7:
      return (((r + c) % 2) + ((r * c) % 3)) % 2 === 0
    default:
      return false
  }
}

function buildCodewords(bytes: Uint8Array, spec: VersionSpec): Uint8Array {
  const totalDataCw = spec.dataCwPerBlock * spec.blocks
  const bits: number[] = []
  const pushBits = (val: number, len: number) => {
    for (let i = len - 1; i >= 0; i--) {
      bits.push((val >> i) & 1)
    }
  }
  // Byte mode indicator (0100) + 8-bit char count (V1–V9)
  pushBits(0b0100, 4)
  pushBits(bytes.length, 8)
  for (let i = 0; i < bytes.length; i++) {
    pushBits(bytes[i], 8)
  }
  const capacityBits = totalDataCw * 8
  // Terminator (up to 4 zero bits)
  const term = Math.min(4, capacityBits - bits.length)
  for (let i = 0; i < term; i++) bits.push(0)
  // Pad to byte boundary
  while (bits.length % 8 !== 0) bits.push(0)

  const dataCw = new Uint8Array(totalDataCw)
  const byteCount = bits.length / 8
  for (let i = 0; i < byteCount; i++) {
    let b = 0
    for (let j = 0; j < 8; j++) {
      b = (b << 1) | bits[i * 8 + j]
    }
    dataCw[i] = b
  }
  // Pad bytes alternating 0xEC, 0x11
  for (let i = byteCount; i < totalDataCw; i++) {
    dataCw[i] = (i - byteCount) % 2 === 0 ? 0xec : 0x11
  }

  // Split into blocks, compute RS ECC per block, then interleave
  const dataBlocks: Uint8Array[] = []
  const ecBlocks: Uint8Array[] = []
  for (let b = 0; b < spec.blocks; b++) {
    const start = b * spec.dataCwPerBlock
    const slice = dataCw.subarray(start, start + spec.dataCwPerBlock)
    dataBlocks.push(slice)
    ecBlocks.push(rsComputeEcc(slice, spec.ecCwPerBlock))
  }

  const out = new Uint8Array(totalDataCw + spec.blocks * spec.ecCwPerBlock)
  let pos = 0
  for (let i = 0; i < spec.dataCwPerBlock; i++) {
    for (let b = 0; b < spec.blocks; b++) {
      out[pos++] = dataBlocks[b][i]
    }
  }
  for (let i = 0; i < spec.ecCwPerBlock; i++) {
    for (let b = 0; b < spec.blocks; b++) {
      out[pos++] = ecBlocks[b][i]
    }
  }
  return out
}

function buildMatrix(spec: VersionSpec, codewords: Uint8Array): boolean[][] {
  const n = spec.size
  const isFunc: boolean[][] = Array.from({ length: n }, () => Array(n).fill(false))
  const modules: boolean[][] = Array.from({ length: n }, () => Array(n).fill(false))

  const setFunc = (r: number, c: number, dark: boolean) => {
    if (r >= 0 && r < n && c >= 0 && c < n) {
      modules[r][c] = dark
      isFunc[r][c] = true
    }
  }

  // 1. Three 7x7 finder patterns + 1-module white separator
  const drawFinder = (top: number, left: number) => {
    for (let dr = -1; dr <= 7; dr++) {
      for (let dc = -1; dc <= 7; dc++) {
        const r = top + dr
        const c = left + dc
        if (r < 0 || r >= n || c < 0 || c >= n) continue
        const inOuter = dr >= 0 && dr <= 6 && dc >= 0 && dc <= 6
        const onBorder = dr === 0 || dr === 6 || dc === 0 || dc === 6
        const inInner = dr >= 2 && dr <= 4 && dc >= 2 && dc <= 4
        setFunc(r, c, inOuter && (onBorder || inInner))
      }
    }
  }
  drawFinder(0, 0)
  drawFinder(0, n - 7)
  drawFinder(n - 7, 0)

  // 2. Timing patterns (row 6 & col 6)
  for (let i = 8; i < n - 8; i++) {
    setFunc(6, i, i % 2 === 0)
    setFunc(i, 6, i % 2 === 0)
  }

  // 3. Alignment patterns (5x5)
  const centers = spec.alignCenters
  for (const cr of centers) {
    for (const cc of centers) {
      const overlapsFinder =
        (cr <= 8 && cc <= 8) || (cr <= 8 && cc >= n - 9) || (cr >= n - 9 && cc <= 8)
      if (overlapsFinder) continue
      for (let dr = -2; dr <= 2; dr++) {
        for (let dc = -2; dc <= 2; dc++) {
          const dist = Math.max(Math.abs(dr), Math.abs(dc))
          setFunc(cr + dr, cc + dc, dist !== 1)
        }
      }
    }
  }

  // 4. Reserve format information cells + fixed dark module
  for (let i = 0; i <= 8; i++) {
    if (i !== 6) {
      setFunc(8, i, false)
      setFunc(i, 8, false)
    }
  }
  for (let i = 0; i < 8; i++) {
    setFunc(8, n - 1 - i, false)
  }
  for (let i = 0; i < 7; i++) {
    setFunc(n - 1 - i, 8, false)
  }
  // Always-dark module at (4*version + 9, 8)
  setFunc(4 * spec.version + 9, 8, true)

  // 5. Place data + ECC bits in standard upward/downward zigzag
  let bitIdx = 0
  const totalBits = codewords.length * 8
  let upward = true
  for (let right = n - 1; right >= 1; right -= 2) {
    if (right === 6) right = 5
    for (let step = 0; step < n; step++) {
      const r = upward ? n - 1 - step : step
      for (let dx = 0; dx < 2; dx++) {
        const c = right - dx
        if (isFunc[r][c]) continue
        let dark = false
        if (bitIdx < totalBits) {
          dark = ((codewords[bitIdx >> 3] >> (7 - (bitIdx & 7))) & 1) === 1
          bitIdx++
        }
        modules[r][c] = dark
      }
    }
    upward = !upward
  }

  const writeFormat = (grid: boolean[][], mask: number) => {
    const bits = computeFormatBitsM(mask)
    // bit 14 = MSB placed first
    const getBit = (idx: number) => ((bits >> idx) & 1) === 1
    // Around top-left finder
    for (let i = 0; i <= 5; i++) grid[8][i] = getBit(14 - i)
    grid[8][7] = getBit(8)
    grid[8][8] = getBit(7)
    grid[7][8] = getBit(6)
    for (let i = 0; i <= 5; i++) grid[5 - i][8] = getBit(5 - i)
    // Bottom-left & top-right
    for (let i = 0; i < 7; i++) grid[n - 1 - i][8] = getBit(14 - i)
    for (let i = 0; i < 8; i++) grid[8][n - 8 + i] = getBit(7 - i)
  }

  // 6. Evaluate all 8 masks and pick minimum penalty score
  let bestGrid = modules
  let bestPenalty = Number.POSITIVE_INFINITY
  for (let mask = 0; mask < 8; mask++) {
    const cand = modules.map((row, r) =>
      row.map((val, c) => (isFunc[r][c] ? val : val !== maskPredicate(mask, r, c))),
    )
    writeFormat(cand, mask)
    const penalty = evaluatePenalty(cand)
    if (penalty < bestPenalty) {
      bestPenalty = penalty
      bestGrid = cand
    }
  }
  return bestGrid
}

function evaluatePenalty(grid: boolean[][]): number {
  const n = grid.length
  let score = 0

  // Rule 1: 5+ consecutive same-color modules in row/col
  for (let r = 0; r < n; r++) {
    let runColor = grid[r][0]
    let runLen = 1
    for (let c = 1; c < n; c++) {
      if (grid[r][c] === runColor) {
        runLen++
      } else {
        if (runLen >= 5) score += 3 + (runLen - 5)
        runColor = grid[r][c]
        runLen = 1
      }
    }
    if (runLen >= 5) score += 3 + (runLen - 5)
  }
  for (let c = 0; c < n; c++) {
    let runColor = grid[0][c]
    let runLen = 1
    for (let r = 1; r < n; r++) {
      if (grid[r][c] === runColor) {
        runLen++
      } else {
        if (runLen >= 5) score += 3 + (runLen - 5)
        runColor = grid[r][c]
        runLen = 1
      }
    }
    if (runLen >= 5) score += 3 + (runLen - 5)
  }

  // Rule 2: 2x2 same-color blocks
  for (let r = 0; r < n - 1; r++) {
    for (let c = 0; c < n - 1; c++) {
      const v = grid[r][c]
      if (v === grid[r][c + 1] && v === grid[r + 1][c] && v === grid[r + 1][c + 1]) {
        score += 3
      }
    }
  }

  // Rule 4: dark ratio balance
  let darkCount = 0
  for (let r = 0; r < n; r++) {
    for (let c = 0; c < n; c++) {
      if (grid[r][c]) darkCount++
    }
  }
  const pct = (darkCount * 100) / (n * n)
  const dev = Math.floor(Math.abs(pct - 50) / 5)
  score += dev * 10

  return score
}

/** 将文本编码为标准二维码布尔矩阵（行优先，`true` 表示深色模块）。 */
export function encodeQrMatrix(text: string): boolean[][] {
  const bytes = new TextEncoder().encode(text)
  const spec = VERSION_SPECS_M.find((s) => bytes.length <= s.dataCwPerBlock * s.blocks - 2)
  if (!spec) {
    throw new Error(`二维码载荷超出上限（${bytes.length} 字节，最大 106 字节）`)
  }
  const codewords = buildCodewords(bytes, spec)
  return buildMatrix(spec, codewords)
}

/** 将文本渲染为高清矢量 SVG 字符串（自带 4 模块静音白边，深色/浅色主题下均可秒扫）。 */
export function renderQrSvg(text: string, quietZone = 4): string {
  const matrix = encodeQrMatrix(text)
  const n = matrix.length
  const total = n + quietZone * 2
  const parts: string[] = []
  for (let r = 0; r < n; r++) {
    for (let c = 0; c < n; c++) {
      if (matrix[r][c]) {
        parts.push(`M${c + quietZone},${r + quietZone}h1v1h-1z`)
      }
    }
  }
  return `<svg xmlns="http://www.w3.org/2000/svg" width="100%" height="100%" viewBox="0 0 ${total} ${total}" shape-rendering="crispEdges"><rect width="${total}" height="${total}" fill="#ffffff"/><path d="${parts.join('')}" fill="#0f172a"/></svg>`
}
