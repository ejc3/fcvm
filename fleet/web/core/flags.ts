// The page's switches.

/**
 * The Wall's comparison with EC2 (and Lambda): the text written into the page, the boot-race
 * page, and what the page shows while the fleet sleeps and lists no tile. Off: the site says
 * nothing about it. Awake, the live state decides what is drawn (core/aws.ts), so turning the
 * comparison back on also takes the coordinator's EC2 tiles (`--ec2-tiles`).
 */
export const EC2_COMPARISON: boolean = false;
