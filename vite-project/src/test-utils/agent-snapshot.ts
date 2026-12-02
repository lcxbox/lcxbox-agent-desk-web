/** Sections every full AI Agent session read carries, empty. */
export const fullSnapshotSections = () => ({
    messagePage: { hasMore: false, nextBeforeMessageId: null, limit: 100 },
    commandTasks: [], permissionRequests: [], capabilityGrants: [], skillProposals: [],
});
