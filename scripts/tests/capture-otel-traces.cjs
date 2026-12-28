const { chromium } = require('playwright');
const path = require('node:path');

async function capture() {
  const [ui, ...args] = process.argv.slice(2);
  const traces = new Map();
  for (let i = 0; i < args.length; i += 2) {
    traces.set(args[i], args[i + 1]);
  }

  const output = path.resolve(__dirname, '../../target/otel-screenshots');
  const browser = await chromium.launch();
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 720 } });
    page.setDefaultTimeout(10000);
    const cases = traces.has('vilicus.diagnostic.write')
      ? [['vilicus.diagnostic.write', 'Waiting']]
      : [
          ['vilicus.message.delivered', 'gen_ai.conversation.id'],
          ['vilicus.message.failed', 'UnconfirmedDraft'],
          ['vilicus.session.stuck', 'gen_ai.agent.name'],
        ];
    for (const [name, evidence] of cases) {
      await page.goto(ui + '/trace/' + traces.get(name));
      await page.getByText(name, { exact: true }).click();
      await page.getByText('Tags:', { exact: true }).click();
      for (const value of ['vilicus.session.id', evidence]) {
        await page.getByText(value, { exact: true }).first().waitFor();
      }
      await page.mouse.move(0, 0);
      const file = path.join(output, name + '.png');
      await page.screenshot({ path: file, animations: 'disabled' });
      console.log(file);
    }
  } finally {
    await browser.close();
  }
}

capture().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
