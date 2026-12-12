# Languages

Back to the [project README](../../README.md).

The dialogs are in English plus 44 translations: Arabic, Basque, Belarusian, Bulgarian, Catalan, Chinese
(Simplified and Traditional), Croatian, Czech, Danish, Dutch, English (US and British), Finnish,
French, Galician, Georgian, German, Greek, Hebrew, Hindi, Hungarian, Indonesian, Italian,
Japanese, Korean, Latvian, Lithuanian, Norwegian Bokmål, Occitan, Persian, Polish, Portuguese
(European and Brazilian), Romanian, Russian, Serbian (Cyrillic and Latin), Slovak, Slovenian,
Spanish, Swedish, Thai, Turkish and Ukrainian. Arabic, Hebrew and Persian are laid out right to
left.

## Choosing the language

The language is chosen the way gettext programs choose it: `LANGUAGE` (a colon-separated list,
ignored when the locale is `C` or `POSIX`), else `LC_ALL`, `LC_MESSAGES`, `LANG`. Regional
variants fall back to the language (`pt_PT` to `pt`, `de_AT` to `de`); `sr@latin` is Serbian in
Latin script, `zh_TW` and `zh_HK` Traditional Chinese, `nn` and `no` Bokmål, `en_AU` British
English. Anything else is English. Text in a script the UI font lacks (CJK, Arabic, Thai, …)
needs a font that has it, such as Noto, installed on the system.

## Translating

To add or fix a translation, edit `locales/<portal>/<language>.yml`. `en.yml` is the source:
copy it once per portal directory to a file named after the BCP 47 tag (`pt-BR.yml`,
`sr-Latn.yml`), keep `_version: 1`, the keys and every `%{placeholder}`, and translate the
values. `cargo test i18n` checks that every language has every file and that keys and
placeholders match English. Counts such as `%{count}` have no plural forms, so word them to read
right for any number.

## Right to left

In Arabic, Hebrew and Persian every dialog is mirrored the way GTK mirrors a box: layouts, the file chooser's sidebar and columns, the end of a line for text and buttons, popup menus (they open from the opposite edge), and the file chooser's grid, whose Left and Right keys move toward where reading starts. Text fields shape bidirectional text and move the caret in visual order. The font must have the script (see above).
