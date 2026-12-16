import { HeadContent, Outlet, Scripts, createRootRoute } from '@tanstack/react-router'
import { AppErrorPage, NotFoundPage } from './-rootPages'
import { Toaster } from '#/components/ui/sonner'
import { TooltipProvider } from '#/components/ui/tooltip'
import { ThemeProvider } from 'next-themes'
import type { ReactNode } from 'react'

import appCss from '../styles.css?url'

const THEME_INIT_SCRIPT = `(function(){try{var s=window.localStorage.getItem('theme');var p=window.matchMedia('(prefers-color-scheme: dark)').matches?'dark':'light';var t=s==='light'||s==='dark'?s:p;document.documentElement.classList.add(t);document.documentElement.style.colorScheme=t}catch(e){}})();`
const OPENPANEL_ORIGIN = 'https://openpanel.tanmayep.dev'
const OPENPANEL_CLIENT_ID = '6edbcc1c-8742-4ea6-9312-18b529415fea'
const OPENPANEL_INIT_SCRIPT = `window.op=window.op||function(){var n=[];return new Proxy(function(){arguments.length&&n.push([].slice.call(arguments))},{get:function(t,r){return"q"===r?n:function(){n.push([r].concat([].slice.call(arguments)))}},has:function(t,r){return"q"===r}})}();window.op('init',${JSON.stringify({
  apiUrl: `${OPENPANEL_ORIGIN}/api`,
  clientId: OPENPANEL_CLIENT_ID,
  trackScreenViews: true,
  trackOutgoingLinks: true,
  trackAttributes: true,
})});`
const SITE_DESCRIPTION =
  'Drafthouse is a focused collaborative Markdown editor with live cursors, secure sharing, and resilient team document sync.'

export const Route = createRootRoute({
  head: () => ({
    meta: [
      { charSet: 'utf-8' },
      { name: 'viewport', content: 'width=device-width, initial-scale=1' },
      { title: 'Drafthouse | Collaborative Markdown Editor for Teams' },
      { name: 'description', content: SITE_DESCRIPTION },
      { name: 'application-name', content: 'Drafthouse' },
      { name: 'robots', content: 'index, follow' },
      { name: 'theme-color', content: '#f5f0df' },
      { property: 'og:type', content: 'website' },
      { property: 'og:site_name', content: 'Drafthouse' },
      { property: 'og:title', content: 'Drafthouse | Collaborative Markdown Editor for Teams' },
      { property: 'og:description', content: SITE_DESCRIPTION },
      { property: 'og:image', content: '/logo512.png' },
      { name: 'twitter:card', content: 'summary_large_image' },
      { name: 'twitter:title', content: 'Drafthouse | Collaborative Markdown Editor for Teams' },
      { name: 'twitter:description', content: SITE_DESCRIPTION },
      { name: 'twitter:image', content: '/logo512.png' },
    ],
    links: [
      { rel: 'stylesheet', href: appCss },
      { rel: 'icon', href: '/favicon.svg', type: 'image/svg+xml' },
      { rel: 'alternate icon', href: '/favicon.ico' },
      { rel: 'apple-touch-icon', href: '/logo192.png' },
      { rel: 'manifest', href: '/manifest.json' },
    ],
  }),
  component: Outlet,
  shellComponent: RootLayout,
  errorComponent: AppErrorPage,
  notFoundComponent: NotFoundPage,
})

function RootLayout({ children }: { children: ReactNode }) {
  return (
    <html lang="en" suppressHydrationWarning>
      <head>
        <script dangerouslySetInnerHTML={{ __html: THEME_INIT_SCRIPT }} />
        <HeadContent />
        {OPENPANEL_CLIENT_ID && (
          <>
            <script dangerouslySetInnerHTML={{ __html: OPENPANEL_INIT_SCRIPT }} />
            <script src={`${OPENPANEL_ORIGIN}/op1.js`} defer async />
          </>
        )}
      </head>
      <body className="font-sans antialiased">
        <ThemeProvider attribute="class" defaultTheme="system" enableSystem disableTransitionOnChange>
          <TooltipProvider delay={300}>
            {children}
            <Toaster richColors position="bottom-right" />
          </TooltipProvider>
        </ThemeProvider>
        <Scripts />
      </body>
    </html>
  )
}
