type Priced<P> = { prices: P; changes?: { from: string; prices: P }[] };

/** A model's prices on the day the list was published. An announced price starts on its day. */
export function pricesOn<P>({ prices, changes }: Priced<P>, published: string): P {
  return changes?.filter(change => change.from <= published.slice(0, 10)).at(-1)?.prices ?? prices;
}
