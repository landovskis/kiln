// @ts-check

/** @type {import('@docusaurus/plugin-content-docs').SidebarsConfig} */
const sidebars = {
  docs: [
    'intro',
    {
      type: 'category',
      label: 'Getting started',
      collapsed: false,
      items: ['getting-started/concepts', 'getting-started/installation', 'getting-started/first-run'],
    },
    {
      type: 'category',
      label: "Operator's guide",
      items: [
        'guide/running',
        'guide/daemon',
        'guide/products',
        'guide/delivery-line',
        {
          type: 'category',
          label: 'The loops',
          items: ['guide/loops/intake', 'guide/loops/plan', 'guide/loops/implement', 'guide/loops/merge', 'guide/loops/deploy', 'guide/loops/ideate', 'guide/loops/feature', 'guide/loops/explore'],
        },
        'guide/workbench',
        'guide/budget',
        'guide/metrics',
        'guide/troubleshooting',
        'guide/upgrading',
      ],
    },
    {
      type: 'category',
      label: 'Reference',
      items: ['reference/cli', 'reference/configuration', 'reference/factory-config'],
    },
    {
      type: 'category',
      label: 'Contributing',
      items: ['contributing/development', 'contributing/architecture'],
    },
    {
      type: 'category',
      label: 'Design and requirements',
      items: ['design', 'prd'],
    },
  ],
};

export default sidebars;
