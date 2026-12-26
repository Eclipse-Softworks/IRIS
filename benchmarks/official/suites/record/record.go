package main

import "fmt"

type Dice struct {
	state int64
	rolls int64
}

func roll(d *Dice, n int64) int64 {
	d.state = (d.state*1103515245 + 12345) % 2147483648
	d.rolls++
	return (d.state / 65536) % n
}

func main() {
	d := Dice{state: 7}
	var sum int64
	for i := 0; i < 3000000; i++ {
		sum += roll(&d, 1000)
	}
	fmt.Printf("%d\n%d\n", sum, d.rolls)
}
