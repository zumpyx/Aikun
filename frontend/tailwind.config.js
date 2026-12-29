/** @type {import('tailwindcss').Config} */
export default {
  content: ['./index.html', './src/**/*.{ts,tsx}'],
  theme: {
    extend: {
      colors: {
        border: '#e5e8ec',
        background: '#f5f7fb',
        foreground: '#17233b',
        muted: { DEFAULT: '#f2f4f6', foreground: '#4f5660' },
        primary: { DEFAULT: '#4338ca', foreground: '#f5f7fb' },
        cobalt: { DEFAULT: '#4338ca', deep: '#1d4ed8' },
        destructive: { DEFAULT: '#b4403a', foreground: '#f5f7fb' },
        card: { DEFAULT: '#ffffff', foreground: '#17233b' },
      },
    },
  },
  plugins: [],
}
