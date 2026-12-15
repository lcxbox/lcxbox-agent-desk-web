import { createContext } from 'react';

// Object editors can narrow their rows to the matching field templates.
export const CustomizedSettings = createContext<readonly string[] | undefined>(undefined);
