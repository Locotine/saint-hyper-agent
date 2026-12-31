const words = (text) =>
  text
    .toLowerCase()
    .split(/[^\p{L}\p{N}]+/u)
    .filter(Boolean);

/** Products that contain every word of the query, the best match first. */
export function search(catalog, query, limit = 10) {
  const wanted = words(query);
  if (wanted.length === 0) return [];
  const hits = [];
  for (const product of catalog.active()) {
    const name = words(product.name);
    let score = 0;
    for (const word of wanted) {
      if (name.includes(word)) score += 3;
      else if (name.some((part) => part.startsWith(word))) score += 2;
      else if (product.tags.includes(word)) score += 1;
      else {
        score = 0;
        break;
      }
    }
    if (score > 0) hits.push({ product, score });
  }
  hits.sort((a, b) => b.score - a.score || a.product.name.localeCompare(b.product.name));
  return hits.slice(0, limit).map((hit) => hit.product);
}
