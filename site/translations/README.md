# Translations

English is the default locale and lives at the site root. A locale exists only
while `site/translations/<locale>/` contains at least one real, hand-written
translation for a manifest slug. There is no machine translation and no fake
locale: `npm run check:i18n` rejects a copied English body.

## Add a translation

1. Create `site/translations/it/docs/memory.md` (the path mirrors the manifest
   slug: `docs/memory`).
2. Plain Markdown, translated `# ` H1 first, no frontmatter. See the sample
   below.
3. Run `npm run check:i18n` and `npm run build`. The locale activates
   automatically: the language selector lists it on docs pages, the sidebar
   label comes from the translated H1, `/it/docs/memory/` is generated, and an
   OG card (`docs-memory-it.png`) is rendered from the translated title.
4. Untranslated pages fall back to the English entry at
   `/it/<slug>/` and Starlight shows its explicit "not yet translated" notice.
   The landing and product pages are English-only, and the language selector is
   hidden there.

## Sample

```markdown
# Memoria tipizzata

La memoria di progetto è tipizzata, con revisione e supersessione. Una riga
`decision` non è un fatto generico: ha un proprietario, una visibilità e una
storia.
```

## Rules

- The file maps to a manifest slug; a translation never invents a page.
- The body must differ from the English source.
- Links resolve as if the file were the English source, so a translator can
  copy the English body and keep every relative link working.
- No frontmatter: the H1 is the title.
