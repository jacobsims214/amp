/**
 * A remark plugin that fits a message's headings under the session page's own
 * structure (#6368, Lighthouse heading-order): the page title is the one h1, so
 * an agent message's headings start at h2 and never skip a level.
 *
 * The heading depths a message actually uses are ranked and renumbered from 2:
 * "## A / #### B" becomes h2 / h3, "# A / ## B / ### C" becomes h2 / h3 / h4.
 * A fixed shift would not do: agents mostly start at "##", which would land on
 * h3 straight after the page's h1. Depths past the sixth rank stay at h6.
 */
interface MdNode { type: string; depth?: number; children?: MdNode[] }

function collect(node: MdNode, into: MdNode[]) {
  if (node.type === 'heading') into.push(node)
  node.children?.forEach(child => collect(child, into))
}

export default function remarkHeadingLevels() {
  return (tree: MdNode) => {
    const headings: MdNode[] = []
    collect(tree, headings)
    const ranks = [...new Set(headings.map(h => h.depth ?? 1))].sort((a, b) => a - b)
    for (const h of headings) h.depth = Math.min(6, 2 + ranks.indexOf(h.depth ?? 1))
  }
}
