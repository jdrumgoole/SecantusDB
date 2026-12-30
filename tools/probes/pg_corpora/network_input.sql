# The inet and cidr input forms: short addresses, implied masks, hexadecimal.
SET search_path = nin, public
select '10/8'::cidr
select '10'::cidr
select '192.168.1'::cidr
select '192.168'::cidr
select '172.16/12'::cidr
select '224'::cidr
select '224.1.2'::cidr
select '240.1.2'::cidr
select '10.1.2.3'::cidr
select '10.1.2.3/8'::cidr
select '10.1/8'::cidr
select '128.1'::cidr
select '10.1.2/16'::cidr
select '10.0.0.0/33'::cidr
select 'x'::cidr
select '10.'::cidr
select '10/8'::inet
select '10.1/16'::inet
select '10.1.2/8'::inet
select '10'::inet
select '10.1.2'::inet
select '10.1.2.3/8'::inet
select '10.1.2.3.4/8'::inet
select '010.1.2.3'::inet
select '10.1.2.3/08'::inet
select '10.1.2.3/'::inet
select '256.1.2.3'::inet
select ' 10.1.2.3'::inet
select '10.1.2.3 '::inet
select '::1'::inet
select '::1/128'::cidr
select '2001:db8::/32'::cidr
select '2001:db8::1/32'::cidr
select '2001:db8::1/32'::inet
# As text: Python 3.13 prints an IPv4-mapped address as 3.12 does not.
select '::ffff:1.2.3.4'::inet::text
select '::1.2.3.4'::inet
select '::10'::cidr
select '10.1/12'::cidr
select '10.16/12'::cidr
select '1.2.3.4/0'::cidr
select '0/0'::cidr
select ''::cidr
select '0x0a01/16'::cidr
select '0x0a010203'::cidr
select '10..1'::cidr
select '/8'::cidr
select '10.1/24'::inet
select '10.1.2.0/20'::cidr
select '10.1.2.0/23'::cidr
select '10.1.3.0/23'::cidr
SET search_path = public
# Leave nothing for the next corpus's catalogue reads to find.
set search_path = public
set client_min_messages = warning
drop schema if exists nin cascade
